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
    pub teams: Arc<crate::teams::Desk>,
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

const LOG_CACHE_MAX: usize = 32;
const LOG_CACHE_MAX_BYTES: usize = 4 << 20;
const LOG_CACHE_TOTAL_MAX_BYTES: usize = 4 << 20;
const LOG_INLINE_DIGEST_MAX: usize = 256 << 10;

#[derive(PartialEq, Eq)]
struct LogCacheKey {
    agent_id: String,
    limited: bool,
    mutation_epoch: u64,
    head_revision: u64,
    after_revision: Option<u64>,
    limit: usize,
    before: Option<String>,
    view_param: Option<String>,
    include_automated: bool,
    include_tool_details: bool,
    budget: bool,
    coordination: Option<String>,
    coordination_read: Option<String>,
}

struct CachedLogEntry {
    key: LogCacheKey,
    view: std::sync::Weak<crate::agent::View>,
    directory: std::sync::Weak<crate::fleet::Directory>,
    etag: String,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
}

#[derive(Default)]
pub struct LogCache(Mutex<Vec<CachedLogEntry>>);

const SNAPSHOT_CACHE_MAX: usize = 8;
const SNAPSHOT_CACHE_TOTAL_MAX_BYTES: usize = 8 << 20;
const SCOPED_SNAPSHOT_CACHE_MAX: usize = 4;
const SCOPED_SNAPSHOT_CACHE_TOTAL_MAX_BYTES: usize = 4 << 20;
const SNAPSHOT_TTL_QUIET_MS: i64 = 60_000;
const ONE_AGENT_CACHE_MAX: usize = 32;
const BG_JOBS_CACHE_MAX: usize = 4;
const BG_JOBS_TTL_QUIET_MS: i64 = 15_000;
const BG_JOBS_TTL_ACTIVE_MS: i64 = 1_000;
const HOT_ROUTE_CACHE_MAX: usize = 16;
const HOT_ROUTE_CACHE_MAX_BYTES: usize = 4 << 20;
const HOT_ROUTE_CACHE_TOTAL_MAX_BYTES: usize = 4 << 20;
const MODEL_OPTIONS_TTL_MS: i64 = 300_000;
/// Bounded wait budget for a cold `/agent-model-options` live CLI probe when no disk cache
/// exists yet. Fast local/test probes complete in ~10-40 ms and return live discovery on the
/// first request; slow external CLIs continue in the background while the HTTP caller receives
/// an immediate file/catalogue baseline and subsequent requests hit RAM in <1 ms.
const MODEL_OPTIONS_COLD_WAIT: Duration = Duration::from_millis(400);
const MODEL_OPTIONS_DISK_CACHE_FILE: &str = "model-options-cache.json";
const MODEL_OPTIONS_DISK_SCHEMA: u32 = 1;
const HARNESS_PROVIDERS_TTL_MS: i64 = 30_000;
const BACKEND_USAGE_TTL_MS: i64 = 10_000;

/// Tracks `crate::quota::Rows` across `quota::rows()` reads without suffering from
/// `quota::Desk::looked()` bumping `limits.version()` on read-only probes.
#[derive(Default)]
struct QuotaTracker {
    last_seen_version: u64,
    content_epoch: u64,
    rows: Option<Arc<crate::quota::Rows>>,
}

impl QuotaTracker {
    fn current_epoch(&self, limits_version: u64) -> Option<u64> {
        (self.rows.is_some() && self.last_seen_version == limits_version)
            .then_some(self.content_epoch)
    }

    fn content_epoch(&self) -> u64 {
        self.content_epoch
    }

    fn matches(&self, limits_version: u64, expected_content_epoch: u64) -> bool {
        self.rows.is_some()
            && self.last_seen_version == limits_version
            && self.content_epoch == expected_content_epoch
    }

    fn record(
        &mut self,
        rows: Arc<crate::quota::Rows>,
        limits_before: u64,
        limits_after: u64,
    ) -> Option<u64> {
        // `quota::rows()` calls `Desk::looked()` twice (Codex + Claude). Only bless the new
        // version when no concurrent external quota write raced with our read.
        if limits_after != limits_before.wrapping_add(2) {
            return None;
        }
        if self.rows.as_deref() != Some(rows.as_ref()) {
            self.content_epoch = self.content_epoch.wrapping_add(1).max(1);
            self.rows = Some(rows);
        }
        self.last_seen_version = limits_after;
        Some(self.content_epoch)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirStamp {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

fn dir_stamp_if_quiet(path: &std::path::Path) -> Option<Option<DirStamp>> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => meta,
        Ok(_) => return Some(None),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Some(None);
        }
        Err(_) => return None,
    };
    if let Ok(modified) = meta.modified()
        && let Ok(age) = SystemTime::now().duration_since(modified)
        && age < Duration::from_millis(50)
    {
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

struct CachedCallsProbe {
    root: std::path::PathBuf,
    dir_stamp: DirStamp,
    kept_epoch: u64,
    mutation_epoch: u64,
    child_stamps: Vec<(std::path::PathBuf, Option<crate::owner::FileStamp>)>,
    hash: u64,
}

#[derive(PartialEq, Eq)]
struct SnapshotCacheKey {
    without_archived: bool,
    limited: bool,
    directory_epoch: u64,
    computer_jobs_epoch: u64,
    janitors_kept_epoch: u64,
    quota_epoch: u64,
    seats_told: bool,
    teams_version: u64,
    calls_hash: u64,
    owners_stamp: Option<crate::owner::FileStamp>,
    forks_stamp: Option<crate::owner::FileStamp>,
    mcp_servers: Arc<Vec<String>>,
    quota_auth_stamps: Vec<Option<crate::owner::FileStamp>>,
    faces_stamps: (Option<DirStamp>, Option<DirStamp>),
    voice_names_sig: Option<String>,
    ears_profile: (String, String, String),
}

struct SnapshotCacheProbe {
    key: SnapshotCacheKey,
    quota_ready: bool,
    availability_quota: Arc<crate::quota::Rows>,
    cartesia_voices: Option<Arc<Vec<Value>>>,
    calls_taking: Option<(HashSet<String>, HashSet<String>)>,
}

struct CachedSnapshot {
    key: SnapshotCacheKey,
    directory: std::sync::Weak<Directory>,
    availability_quota: std::sync::Weak<crate::quota::Rows>,
    cartesia_voices: Option<std::sync::Weak<Vec<Value>>>,
    views: Vec<std::sync::Weak<crate::agent::View>>,
    alive_hash: u64,
    etag: String,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
    cached_at_ms: i64,
    ttl_ms: i64,
}

/// Post-`bound_privacy` cached `/agents/snapshot` entry strictly keyed by `tagged::Caller`
/// so non-owner readers (`Reader::Agent`, `Reader::Unknown`, `Reader::Elsewhere`) reuse
/// pre-serialized blanked bytes without any cross-caller privacy leakage.
struct ScopedCachedSnapshot {
    caller: crate::tagged::Caller,
    key: SnapshotCacheKey,
    directory: std::sync::Weak<Directory>,
    availability_quota: std::sync::Weak<crate::quota::Rows>,
    cartesia_voices: Option<std::sync::Weak<Vec<Value>>>,
    views: Vec<std::sync::Weak<crate::agent::View>>,
    alive_hash: u64,
    etag: String,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
    cached_at_ms: i64,
    ttl_ms: i64,
}

#[derive(Clone)]
struct SnapshotCacheHint {
    ttl_ms: i64,
    directory: Arc<Directory>,
    cached_at_ms: i64,
    quota_epoch: Option<u64>,
    limits_after: u64,
}

#[derive(PartialEq, Eq)]
struct OneAgentCacheKey {
    agent_id: String,
    limited: bool,
    directory_epoch: u64,
    computer_jobs_epoch: u64,
    janitors_kept_epoch: u64,
    alive_ms: Option<i64>,
    quota_epoch: u64,
    seats_told: bool,
    teams_version: u64,
    calls_hash: u64,
    owners_stamp: Option<crate::owner::FileStamp>,
    forks_stamp: Option<crate::owner::FileStamp>,
    quota_auth_stamps: Vec<Option<crate::owner::FileStamp>>,
    faces_stamps: (Option<DirStamp>, Option<DirStamp>),
    voice_names_sig: Option<String>,
    ears_profile: (String, String, String),
}

struct CachedOneAgent {
    key: OneAgentCacheKey,
    directory: std::sync::Weak<Directory>,
    availability_quota: std::sync::Weak<crate::quota::Rows>,
    cartesia_voices: Option<std::sync::Weak<Vec<Value>>>,
    view: std::sync::Weak<crate::agent::View>,
    descendants: Vec<(usize, std::sync::Weak<crate::agent::View>)>,
    etag: String,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
    cached_at_ms: i64,
    ttl_ms: i64,
}

struct CachedBackgroundJobs {
    limited: bool,
    snapshot_revision: u64,
    directory: std::sync::Weak<Directory>,
    etag: String,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
    cached_at_ms: i64,
    ttl_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotRouteKind {
    ModelOptions,
    HarnessProviders,
    BackendUsage,
}

#[derive(Clone, PartialEq, Eq)]
struct HotRouteKey {
    kind: HotRouteKind,
    query: String,
    accounts: bool,
    mutation_epoch: u64,
    directory_epoch: u64,
    seats_told: bool,
    models_generation: u64,
    usage_epoch: u64,
    kept_epoch: u64,
    stamps: Vec<Option<crate::owner::FileStamp>>,
}

struct CachedHotRoute {
    key: HotRouteKey,
    limits_version: u64,
    quota_content_epoch: u64,
    from_disk: bool,
    directory: std::sync::Weak<Directory>,
    availability_quota: std::sync::Weak<crate::quota::Rows>,
    etag: String,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
    cached_at_ms: i64,
    ttl_ms: i64,
}

#[derive(Serialize, Deserialize)]
struct PersistedModelOptions {
    schema_version: u32,
    host_contract: u64,
    deployed_version: String,
    seats_told: bool,
    keeps_sign_in: bool,
    stamps_sig: String,
    saved_at_ms: i64,
    body_json: String,
}

type CachedMcpServers = (Option<crate::owner::FileStamp>, Arc<Vec<String>>);

#[derive(Default)]
pub struct SnapshotCache {
    snapshots: Mutex<Vec<CachedSnapshot>>,
    scoped_snapshots: Mutex<Vec<ScopedCachedSnapshot>>,
    one_agent: Mutex<Vec<CachedOneAgent>>,
    background_jobs: Mutex<Vec<CachedBackgroundJobs>>,
    snapshot_delta: crate::delta::KeyedDeltaLog,
    jobs_delta: crate::delta::KeyedDeltaLog,
    hot_routes: Mutex<Vec<CachedHotRoute>>,
    quota_tracker: Mutex<QuotaTracker>,
    calls_probe: Mutex<Option<CachedCallsProbe>>,
    mcp_cache: Mutex<Option<CachedMcpServers>>,
    mutation_epoch: AtomicU64,
    model_options_refreshing: AtomicBool,
    model_options_disk_loaded: AtomicBool,
    snapshot_fill: tokio::sync::Mutex<()>,
    scoped_snapshot_fill: tokio::sync::Mutex<()>,
    model_options_fill: tokio::sync::Mutex<()>,
    harness_providers_fill: tokio::sync::Mutex<()>,
    backend_usage_fill: tokio::sync::Mutex<()>,
}

impl SnapshotCache {
    fn quota_epoch(&self, limits_version: u64) -> Option<u64> {
        self.quota_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current_epoch(limits_version)
    }

    fn quota_content_epoch(&self) -> u64 {
        self.quota_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .content_epoch()
    }

    fn quota_matches(&self, limits_version: u64, expected_content_epoch: u64) -> bool {
        self.quota_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .matches(limits_version, expected_content_epoch)
    }

    fn record_quota_rows(
        &self,
        rows: Arc<crate::quota::Rows>,
        limits_before: u64,
        limits_after: u64,
    ) -> Option<u64> {
        self.quota_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(rows, limits_before, limits_after)
    }
}

/// ABA-safe identity comparison for live `Weak<T>` handles obtained via `Arc::downgrade`.
/// Because a live `Weak<T>` pins the `ArcInner<T>` allocation at its address until dropped,
/// pointer equality against a live `&Arc<T>` cannot suffer ABA and avoids touching the
/// control block's atomic refcount cache line.
fn weak_arc_eq<T>(kept: &std::sync::Weak<T>, live: &Arc<T>) -> bool {
    std::ptr::eq(kept.as_ptr(), Arc::as_ptr(live))
}

fn opt_weak_arc_eq<T>(kept: Option<&std::sync::Weak<T>>, live: Option<&Arc<T>>) -> bool {
    match (kept, live) {
        (None, None) => true,
        (Some(k), Some(l)) => weak_arc_eq(k, l),
        _ => false,
    }
}

/// Returns `last_alive_ms` only when it actually affects the serialized availability row
/// (`state == "busy"` or `state == "unresponsive"`). Normal `"ok"` live turns omit `last_alive_ms`
/// and are bounded by `row_next_transition_ms` (`alive + UNRESPONSIVE_AFTER_MS`), so
/// streaming output tokens never bust the snapshot cache.
fn relevant_alive_ms(member: &Member, view: &crate::agent::View, now_ms: i64) -> Option<i64> {
    let live = view.status.live.as_ref()?;
    let alive = member.agent.last_alive_ms()?;
    let waits = view.owner_waits.steer.is_some()
        || view.owner_waits.after_turn.is_some()
        || view.owner_waits.take_over.is_some();
    let unresponsive = !live.stopping
        && now_ms.saturating_sub(alive) >= crate::availability::UNRESPONSIVE_AFTER_MS;
    (waits || unresponsive).then_some(alive)
}

fn views_and_alive_match(
    kept: &[std::sync::Weak<crate::agent::View>],
    kept_alive_hash: u64,
    directory: &Directory,
    now_ms: i64,
) -> bool {
    let total = directory.members.len() + directory.janitors.len();
    if kept.len() != total {
        return false;
    }
    let mut alive_hash: u64 = 0xcbf29ce484222325;
    for (idx, (weak, member)) in kept
        .iter()
        .zip(directory.members.iter().chain(&directory.janitors))
        .enumerate()
    {
        let current = member.agent.view();
        if !weak_arc_eq(weak, &current) {
            return false;
        }
        if current.status.live.is_some()
            && let Some(alive) = relevant_alive_ms(member, &current, now_ms)
        {
            alive_hash = fnv1a_u64(alive_hash, &(idx as u64).to_le_bytes());
            alive_hash = fnv1a_u64(alive_hash, &alive.to_le_bytes());
        }
    }
    alive_hash == kept_alive_hash
}

fn collect_views_and_alive(
    directory: &Directory,
    now_ms: i64,
) -> (Vec<std::sync::Weak<crate::agent::View>>, u64) {
    let mut views = Vec::with_capacity(directory.members.len() + directory.janitors.len());
    let mut alive_hash: u64 = 0xcbf29ce484222325;
    for (idx, member) in directory
        .members
        .iter()
        .chain(&directory.janitors)
        .enumerate()
    {
        let current = member.agent.view();
        if current.status.live.is_some()
            && let Some(alive) = relevant_alive_ms(member, &current, now_ms)
        {
            alive_hash = fnv1a_u64(alive_hash, &(idx as u64).to_le_bytes());
            alive_hash = fnv1a_u64(alive_hash, &alive.to_le_bytes());
        }
        views.push(Arc::downgrade(&current));
    }
    (views, alive_hash)
}

/// Earliest strictly-future timestamp (`> now_ms`) when an agent's availability row can change
/// solely from wall-clock progression. Past deadlines have already settled and stay constant
/// until state or quota changes, so they never clamp cache TTL to 0.
fn row_next_transition_ms(
    row: &crate::availability::Availability,
    busy: bool,
    last_alive_ms: Option<i64>,
    now_ms: i64,
) -> Option<i64> {
    let mut earliest: Option<i64> = None;
    let mut consider = |at: i64| {
        if at > now_ms {
            earliest = Some(match earliest {
                Some(prev) => prev.min(at),
                None => at,
            });
        }
    };
    if let Some(back) = row.back_at_ms {
        consider(back);
    }
    match row.state {
        "switching_account" => {
            consider(
                row.since_ms
                    .saturating_add(crate::availability::SWITCH_SHOWN_MS),
            );
        }
        "usage_limit" => {
            consider(
                row.since_ms
                    .saturating_add(crate::availability::REFUSAL_SHOWN_MS),
            );
        }
        _ => {}
    }
    if busy
        && row.state != "unresponsive"
        && let Some(alive) = last_alive_ms
    {
        consider(alive.saturating_add(crate::availability::UNRESPONSIVE_AFTER_MS));
    }
    earliest
}

fn snapshot_ttl_ms(agents: &[wire::WireAgentRow], directory: &Directory, now_ms: i64) -> i64 {
    let mut ttl = SNAPSHOT_TTL_QUIET_MS;
    for row in agents {
        let busy = row.busy.unwrap_or(false);
        let last_alive = if busy {
            directory
                .by_session_any(&row.session)
                .and_then(|member| member.agent.last_alive_ms())
        } else {
            None
        };
        if let Some(until) = row.snoozed_until {
            ttl = ttl.min(until.saturating_sub(now_ms).max(0));
            if ttl == 0 {
                break;
            }
        }
        if row.pending_decision_count.unwrap_or(0) > 0
            && let Some(member) = directory.by_session_any(&row.session)
            && let Some(expires_at) = member
                .agent
                .view()
                .books
                .artifacts
                .earliest_pending_decision_expiry(now_ms)
        {
            ttl = ttl.min(expires_at.saturating_sub(now_ms).max(0));
            if ttl == 0 {
                break;
            }
        }
        if let Some(availability) = row.availability.as_ref()
            && let Some(next_at) = row_next_transition_ms(availability, busy, last_alive, now_ms)
        {
            ttl = ttl.min(next_at.saturating_sub(now_ms));
            if ttl == 0 {
                break;
            }
        }
    }
    ttl
}

/// Equivalent of [`snapshot_ttl_ms`] for JSON-value agent rows built on the non-owner path.
fn snapshot_value_ttl_ms(agents: &[Value], directory: &Directory, now_ms: i64) -> i64 {
    let mut ttl = SNAPSHOT_TTL_QUIET_MS;
    for row in agents {
        let busy = row["busy"].as_bool().unwrap_or(false);
        let session = row["session"].as_str().unwrap_or("");
        let last_alive = if busy {
            directory
                .by_session_any(session)
                .and_then(|member| member.agent.last_alive_ms())
        } else {
            None
        };
        if let Some(until) = row.get("snoozed_until").and_then(Value::as_i64) {
            ttl = ttl.min(until.saturating_sub(now_ms).max(0));
            if ttl == 0 {
                break;
            }
        }
        let Some(avail) = row.get("availability").and_then(Value::as_object) else {
            continue;
        };
        let state = match avail.get("state").and_then(Value::as_str) {
            Some("switching_account") => "switching_account",
            Some("usage_limit") => "usage_limit",
            Some("unresponsive") => "unresponsive",
            Some("restarting") => "restarting",
            Some("busy") => "busy",
            _ => "ok",
        };
        let availability = crate::availability::Availability {
            state,
            text: String::new(),
            since_ms: avail.get("since_ms").and_then(Value::as_i64).unwrap_or(0),
            back_at_ms: avail.get("back_at_ms").and_then(Value::as_i64),
            queue_ahead: 0,
            last_alive_ms: None,
        };
        if let Some(next_at) = row_next_transition_ms(&availability, busy, last_alive, now_ms) {
            ttl = ttl.min(next_at.saturating_sub(now_ms));
            if ttl == 0 {
                break;
            }
        }
    }
    ttl
}

/// Resolves `available_mcp_servers` with a `FileStamp` fast path so Claude CLI writes to
/// `~/.claude.json` do not bust the snapshot cache when the MCP server list is unchanged.
async fn resolve_mcp_servers(app: &App) -> Arc<Vec<String>> {
    let claude_json = crate::config::home().join(".claude.json");
    let stamp = crate::owner::FileStamp::snapshot_stamp(Some(&claude_json));
    if let Some(stamp) = stamp {
        let guard = app
            .snapshot_cache
            .mcp_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((cached_stamp, servers)) = guard.as_ref()
            && *cached_stamp == stamp
        {
            return Arc::clone(servers);
        }
    }
    let servers = Arc::new(
        crate::packed::run_heavy(crate::mcp::available)
            .await
            .unwrap_or_default(),
    );
    if let Some(stamp) = stamp {
        *app.snapshot_cache
            .mcp_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((stamp, Arc::clone(&servers)));
    }
    servers
}

fn lookup_owner_snapshot(
    app: &App,
    probe: &SnapshotCacheProbe,
    directory: &Arc<Directory>,
    now_ms: i64,
) -> Option<(String, crate::tagged::ExactDigest, axum::body::Bytes)> {
    let entries = app
        .snapshot_cache
        .snapshots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries
        .iter()
        .find(|entry| {
            entry.key == probe.key
                && now_ms >= entry.cached_at_ms
                && now_ms - entry.cached_at_ms < entry.ttl_ms
                && weak_arc_eq(&entry.directory, directory)
                && weak_arc_eq(&entry.availability_quota, &probe.availability_quota)
                && opt_weak_arc_eq(
                    entry.cartesia_voices.as_ref(),
                    probe.cartesia_voices.as_ref(),
                )
                && views_and_alive_match(&entry.views, entry.alive_hash, directory, now_ms)
        })
        .map(|entry| (entry.etag.clone(), entry.exact_digest, entry.body.clone()))
}

fn lookup_scoped_snapshot(
    app: &App,
    caller: &crate::tagged::Caller,
    probe: &SnapshotCacheProbe,
    directory: &Arc<Directory>,
    now_ms: i64,
) -> Option<(String, crate::tagged::ExactDigest, axum::body::Bytes)> {
    let entries = app
        .snapshot_cache
        .scoped_snapshots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries
        .iter()
        .find(|entry| {
            entry.caller == *caller
                && entry.key == probe.key
                && now_ms >= entry.cached_at_ms
                && now_ms - entry.cached_at_ms < entry.ttl_ms
                && weak_arc_eq(&entry.directory, directory)
                && weak_arc_eq(&entry.availability_quota, &probe.availability_quota)
                && opt_weak_arc_eq(
                    entry.cartesia_voices.as_ref(),
                    probe.cartesia_voices.as_ref(),
                )
                && views_and_alive_match(&entry.views, entry.alive_hash, directory, now_ms)
        })
        .map(|entry| (entry.etag.clone(), entry.exact_digest, entry.body.clone()))
}

fn store_scoped_snapshot(cache: &SnapshotCache, entry: ScopedCachedSnapshot) {
    if entry.body.len() > SCOPED_SNAPSHOT_CACHE_TOTAL_MAX_BYTES {
        return;
    }
    let mut entries = cache
        .scoped_snapshots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries.retain(|existing| {
        !(existing.caller == entry.caller
            && existing.key.without_archived == entry.key.without_archived)
    });
    let mut total_bytes: usize = entries.iter().map(|existing| existing.body.len()).sum();
    while entries.len() >= SCOPED_SNAPSHOT_CACHE_MAX
        || total_bytes.saturating_add(entry.body.len()) > SCOPED_SNAPSHOT_CACHE_TOTAL_MAX_BYTES
    {
        if entries.is_empty() {
            break;
        }
        let evicted = entries.remove(0);
        total_bytes = total_bytes.saturating_sub(evicted.body.len());
    }
    entries.push(entry);
}

fn collect_descendants(
    directory: &Directory,
    root_agent_id: &str,
) -> Vec<(usize, std::sync::Weak<crate::agent::View>)> {
    let mut result = Vec::new();
    let mut stack = vec![root_agent_id];
    let mut visited = HashSet::new();
    visited.insert(root_agent_id);
    while let Some(parent_id) = stack.pop() {
        for (idx, member) in directory.members.iter().enumerate() {
            if member.record.parent_agent_id.as_deref() == Some(parent_id)
                && visited.insert(member.record.agent_id.as_str())
            {
                result.push((idx, Arc::downgrade(&member.agent.view())));
                stack.push(member.record.agent_id.as_str());
            }
        }
    }
    result
}

fn descendants_match(
    kept: &[(usize, std::sync::Weak<crate::agent::View>)],
    directory: &Directory,
) -> bool {
    kept.iter().all(|(idx, weak)| {
        directory
            .members
            .get(*idx)
            .is_some_and(|member| weak_arc_eq(weak, &member.agent.view()))
    })
}

fn fnv1a_u64(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn hash_calls_taking(defaults: &HashSet<String>, available: &HashSet<String>) -> u64 {
    let mut a: Vec<&str> = defaults.iter().map(String::as_str).collect();
    a.sort_unstable();
    let mut b: Vec<&str> = available.iter().map(String::as_str).collect();
    b.sort_unstable();
    let mut hash: u64 = 0xcbf29ce484222325;
    for s in a {
        hash = fnv1a_u64(hash, s.as_bytes());
        hash = fnv1a_u64(hash, &[1]);
    }
    hash = fnv1a_u64(hash, &[0xff]);
    for s in b {
        hash = fnv1a_u64(hash, s.as_bytes());
        hash = fnv1a_u64(hash, &[2]);
    }
    hash
}

/// Fast-path probe for live-call profiles (`agent-live/profiles`), avoiding async Mutex +
/// `spawn_blocking` directory scans when directory/profile file stamps and fleet `kept_epoch`
/// are unchanged.
async fn probe_calls_taking(
    app: &App,
    kept_epoch: u64,
    mutation_epoch: u64,
) -> (u64, Option<(HashSet<String>, HashSet<String>)>) {
    let profiles_dir = app.config.data_dir.join("agent-live").join("profiles");
    let dir_stamp = dir_stamp_if_quiet(&profiles_dir);
    if matches!(dir_stamp, Some(None)) {
        return (0, None);
    }
    if let Some(Some(stamp)) = dir_stamp {
        let cached_hash = {
            let guard = app
                .snapshot_cache
                .calls_probe
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.as_ref().and_then(|entry| {
                (entry.root == profiles_dir
                    && entry.dir_stamp == stamp
                    && entry.kept_epoch == kept_epoch
                    && entry.mutation_epoch == mutation_epoch
                    && entry.child_stamps.iter().all(|(path, expected)| {
                        crate::owner::FileStamp::snapshot_stamp(Some(path.as_path()))
                            == Some(*expected)
                    }))
                .then_some(entry.hash)
            })
        };
        if let Some(hash) = cached_hash {
            return (hash, None);
        }
    }
    let taking = app.calls.taking(app).await;
    let hash = hash_calls_taking(&taking.0, &taking.1);
    if let Some(Some(stamp)) = dir_stamp
        && let Ok(entries) = std::fs::read_dir(&profiles_dir)
    {
        let mut child_stamps = Vec::new();
        let mut ok = true;
        for entry in entries.take(65) {
            if child_stamps.len() >= 64 {
                ok = false;
                break;
            }
            let Ok(entry) = entry else {
                ok = false;
                break;
            };
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                let path = entry.path().join("profile.json");
                let Some(file_stamp) = crate::owner::FileStamp::snapshot_stamp(Some(&path)) else {
                    ok = false;
                    break;
                };
                child_stamps.push((path, file_stamp));
            }
        }
        if ok
            && app.fleet.kept_epoch() == kept_epoch
            && app.snapshot_cache.mutation_epoch.load(Ordering::Acquire) == mutation_epoch
        {
            *app.snapshot_cache
                .calls_probe
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CachedCallsProbe {
                root: profiles_dir,
                dir_stamp: stamp,
                kept_epoch,
                mutation_epoch,
                child_stamps,
                hash,
            });
        }
    }
    (hash, Some(taking))
}

async fn snapshot_cache_key(
    app: &App,
    directory: &Arc<Directory>,
    without_archived: bool,
    limited: bool,
) -> Option<SnapshotCacheProbe> {
    if crate::agent_transit::has_running() {
        return None;
    }
    let owners_stamp = crate::owner::FileStamp::snapshot_stamp(app.config.speech_keys.as_deref())?;
    let host_cfg = crate::config::host_config_file();
    let forks_stamp = crate::owner::FileStamp::snapshot_stamp(host_cfg.as_deref())?;
    let mcp_servers = resolve_mcp_servers(app).await;
    let quota_auth_stamps = quota_auth_stamps()?;
    let faces_stamps = faces_dir_stamps(app)?;
    let directory_epoch = app.fleet.directory_epoch();
    let computer_jobs_epoch = if app.config.contact_pictures {
        app.fleet.computer_jobs_epoch()
    } else {
        0
    };
    let janitors_kept_epoch = if directory.janitors.is_empty() {
        0
    } else {
        app.fleet.janitors_kept_epoch()
    };
    let kept_epoch = app.fleet.kept_epoch();
    let mutation_epoch = app.snapshot_cache.mutation_epoch.load(Ordering::Acquire);
    let (calls_hash, calls_taking) = probe_calls_taking(app, kept_epoch, mutation_epoch).await;
    let quota_epoch_opt = app.snapshot_cache.quota_epoch(app.limits.version());
    let availability_quota = Arc::clone(&app.hub.availability_quota.borrow());
    let voice_names_sig = app.mouth.cached_voice_names_sig();
    let cartesia_voices = app.mouth.cartesia_voices_ref();
    let ears_profile = app.ears.as_profiled(directory);
    Some(SnapshotCacheProbe {
        key: SnapshotCacheKey {
            without_archived,
            limited,
            directory_epoch,
            computer_jobs_epoch,
            janitors_kept_epoch,
            quota_epoch: quota_epoch_opt.unwrap_or(0),
            seats_told: app.seats.told(),
            teams_version: app.teams.version(),
            calls_hash,
            owners_stamp,
            forks_stamp,
            mcp_servers,
            quota_auth_stamps,
            faces_stamps,
            voice_names_sig,
            ears_profile,
        },
        quota_ready: quota_epoch_opt.is_some(),
        availability_quota,
        cartesia_voices,
        calls_taking,
    })
}

pub(crate) fn is_owner_reader(principal: &Principal, headers: &HeaderMap) -> bool {
    matches!(
        principal,
        Principal::Administrator | Principal::Device { .. }
    ) && headers
        .get(crate::turn_identity::HEADER)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|token| token.trim().is_empty())
        && !crate::coordination::from_a_peer(headers)
}

/// Zero-allocation `If-None-Match` check across one or more header values.
pub(crate) fn if_none_match_hits(headers: &HeaderMap, tag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|held| crate::tagged::matches(held, tag))
}

fn tag_ignoring_json_fields(caller: &crate::tagged::Caller, body: &[u8], keys: &[&[u8]]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut digest = Sha256::new();
    digest.update(if caller.limited {
        b"limited"
    } else {
        b"full\0\0\0"
    });
    digest.update(b"owner\0");
    let mut rest = body;
    while let Some((pos, key_len)) = find_next_json_key(rest, keys) {
        let after_key = pos + key_len;
        digest.update(&rest[..after_key]);
        rest = &rest[after_key..];
        let ws = rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let after_ws = &rest[ws..];
        if after_ws.first() == Some(&b'"')
            && let Some(end_quote) = after_ws[1..].iter().position(|&b| b == b'"')
        {
            digest.update(b"\"*\"");
            rest = &after_ws[end_quote + 2..];
            continue;
        }
        let has_minus = after_ws.first() == Some(&b'-');
        let mut num_len = usize::from(has_minus);
        num_len += after_ws[num_len..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if num_len > usize::from(has_minus) {
            digest.update(b"*");
            rest = &after_ws[num_len..];
        }
    }
    if !rest.is_empty() {
        digest.update(rest);
    }
    let finalized = digest.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&finalized[..16]);
    crate::tagged::hex16(&out)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let limit = haystack.len() - needle.len();
    let mut offset = 0;
    while offset <= limit {
        let rel = haystack[offset..=limit].iter().position(|&b| b == first)?;
        let pos = offset + rel;
        if &haystack[pos..pos + needle.len()] == needle {
            return Some(pos);
        }
        offset = pos + 1;
    }
    None
}

fn find_next_json_key(bytes: &[u8], keys: &[&[u8]]) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for &key in keys {
        if bytes.len() < key.len() {
            continue;
        }
        let limit = best.map_or(bytes.len(), |(pos, _)| (pos + key.len()).min(bytes.len()));
        let haystack = &bytes[..limit];
        if let Some(pos) = find_subslice(haystack, key) {
            best = match best {
                Some((prev, _)) if prev <= pos => best,
                _ => Some((pos, key.len())),
            };
        }
    }
    best
}

fn has_empty_limit_events(bytes: &[u8]) -> bool {
    find_subslice(bytes, b"\"limit_events\":[]").is_some()
}

/// Bounds `/backend-usage` cache TTL to the earliest strictly-future `resets_at` timestamp in the
/// response so quota window rollovers invalidate on time without ever clamping past resets to 0.
fn backend_usage_ttl_ms(bytes: &[u8], now_ms: i64) -> i64 {
    const KEY: &[u8] = b"\"resets_at\":";
    let mut ttl = BACKEND_USAGE_TTL_MS;
    let mut rest = bytes;
    while let Some(pos) = find_subslice(rest, KEY) {
        rest = &rest[pos + KEY.len()..];
        let ws = rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let after_ws = &rest[ws..];
        if after_ws.first() == Some(&b'"')
            && let Some(end) = after_ws[1..].iter().position(|&b| b == b'"')
        {
            if let Ok(text) = std::str::from_utf8(&after_ws[1..1 + end])
                && let Some(reset_ms) = clarp_kernel::quota::from_text(text)
                && reset_ms > now_ms
            {
                ttl = ttl.min(reset_ms.saturating_sub(now_ms));
            }
            rest = &after_ws[end + 2..];
        }
    }
    ttl
}

fn store_hot_route(cache: &SnapshotCache, entry: CachedHotRoute) {
    let mut entries = cache
        .hot_routes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries.retain(|existing| {
        !(existing.key.kind == entry.key.kind
            && existing.key.query == entry.key.query
            && existing.key.accounts == entry.key.accounts)
    });
    let mut total_bytes: usize = entries.iter().map(|existing| existing.body.len()).sum();
    while entries.len() >= HOT_ROUTE_CACHE_MAX
        || total_bytes.saturating_add(entry.body.len()) > HOT_ROUTE_CACHE_TOTAL_MAX_BYTES
    {
        if entries.is_empty() {
            break;
        }
        let evicted = entries.remove(0);
        total_bytes = total_bytes.saturating_sub(evicted.body.len());
    }
    entries.push(entry);
}

struct ResetModelOptionsRefresh(Arc<SnapshotCache>);

impl Drop for ResetModelOptionsRefresh {
    fn drop(&mut self) {
        self.0
            .model_options_refreshing
            .store(false, Ordering::Release);
    }
}

fn model_options_disk_path(app: &App) -> Option<std::path::PathBuf> {
    if std::env::var_os("CLARP_SEALED").is_some_and(|v| !v.is_empty()) {
        return None;
    }
    let dir = &app.config.data_dir;
    (!dir.as_os_str().is_empty() && dir.is_dir()).then(|| dir.join(MODEL_OPTIONS_DISK_CACHE_FILE))
}

fn model_options_disk_sig(stamps: &[Option<crate::owner::FileStamp>]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut digest = Sha256::new();
    let debug_stamps = format!("{stamps:?}");
    digest.update((debug_stamps.len() as u64).to_le_bytes());
    digest.update(debug_stamps.as_bytes());
    for var in [
        "HOME",
        "PATH",
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CONFIG_FILE",
        "CODEX_HOME",
        "ANTHROPIC_MODEL",
    ] {
        let val = std::env::var(var).unwrap_or_default();
        digest.update((val.len() as u64).to_le_bytes());
        digest.update(val.as_bytes());
    }
    for tool in [
        "claude", "codex", "agy-acp", "grok", "opencode", "deepseek", "muse",
    ] {
        let prog = clarp_backend::program(tool).unwrap_or_default();
        digest.update((prog.len() as u64).to_le_bytes());
        digest.update(prog.as_bytes());
    }
    let finalized = digest.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&finalized[..16]);
    crate::tagged::hex16(&out)
}

fn write_model_options_disk(path: &std::path::Path, record: &PersistedModelOptions) {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let Some(parent) = path.parent() else {
        return;
    };
    let Ok(payload) = serde_json::to_vec(record) else {
        return;
    };
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".model-options-cache.{}.{seq}.tmp",
        std::process::id()
    ));
    if std::fs::write(&tmp, payload).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn read_model_options_disk(
    path: &std::path::Path,
    expected_contract: u64,
    expected_version: &str,
    expected_seats: bool,
    expected_keeps_sign_in: bool,
    expected_sig: &str,
) -> Option<(axum::body::Bytes, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > (HOT_ROUTE_CACHE_MAX_BYTES + 8192) as u64 {
        return None;
    }
    let raw = std::fs::read(path).ok()?;
    let record: PersistedModelOptions = serde_json::from_slice(&raw).ok()?;
    if record.schema_version != MODEL_OPTIONS_DISK_SCHEMA
        || record.host_contract != expected_contract
        || record.deployed_version != expected_version
        || record.seats_told != expected_seats
        || record.keeps_sign_in != expected_keeps_sign_in
        || record.stamps_sig != expected_sig
        || record.body_json.is_empty()
        || record.body_json.len() > HOT_ROUTE_CACHE_MAX_BYTES
    {
        return None;
    }
    if !serde_json::from_str::<Value>(&record.body_json)
        .ok()
        .is_some_and(|v| v.is_object())
    {
        return None;
    }
    Some((
        axum::body::Bytes::from(record.body_json.into_bytes()),
        record.saved_at_ms,
    ))
}

fn spawn_persist_model_options_disk(
    app: &App,
    key: &HotRouteKey,
    saved_at_ms: i64,
    bytes: &axum::body::Bytes,
) {
    if key.kind != HotRouteKind::ModelOptions
        || !key.query.is_empty()
        || bytes.len() > HOT_ROUTE_CACHE_MAX_BYTES
    {
        return;
    }
    let Some(path) = model_options_disk_path(app) else {
        return;
    };
    let Ok(body_json) = std::str::from_utf8(bytes) else {
        return;
    };
    let record = PersistedModelOptions {
        schema_version: MODEL_OPTIONS_DISK_SCHEMA,
        host_contract: HOST_CONTRACT,
        deployed_version: app.config.deployed_version.clone(),
        seats_told: key.seats_told,
        keeps_sign_in: crate::logins::sign_in::keeps(app),
        stamps_sig: model_options_disk_sig(&key.stamps),
        saved_at_ms,
        body_json: body_json.to_owned(),
    };
    tokio::task::spawn_blocking(move || write_model_options_disk(&path, &record));
}

/// Deduplicated background stale-while-revalidate refresh for `/agent-model-options` so HTTP
/// callers never block indefinitely waiting on slow external CLI subprocesses.
fn spawn_model_options_refresh(
    app: App,
    key: HotRouteKey,
    directory: Arc<Directory>,
    availability_quota: Arc<crate::quota::Rows>,
) {
    let _ = spawn_model_options_refresh_notify(app, key, directory, availability_quota);
}

fn spawn_model_options_refresh_notify(
    app: App,
    key: HotRouteKey,
    directory: Arc<Directory>,
    availability_quota: Arc<crate::quota::Rows>,
) -> Option<tokio::sync::oneshot::Receiver<(String, crate::tagged::ExactDigest, axum::body::Bytes)>>
{
    if app
        .snapshot_cache
        .model_options_refreshing
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return None;
    }
    let (notify_tx, notify_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        use axum::body::HttpBody as _;
        use tower::ServiceExt as _;
        let _reset = ResetModelOptionsRefresh(Arc::clone(&app.snapshot_cache));
        let uri = if key.query.is_empty() {
            "/agent-model-options".to_owned()
        } else {
            format!("/agent-model-options?{}", key.query)
        };
        let Ok(req) = Request::builder().uri(&uri).body(axum::body::Body::empty()) else {
            return;
        };
        let Ok(response) = crate::models::routes()
            .with_state(app.clone())
            .oneshot(req)
            .await;
        if response.status() != StatusCode::OK {
            return;
        }
        let Some(size) = response.body().size_hint().exact() else {
            return;
        };
        if size > HOT_ROUTE_CACHE_MAX_BYTES as u64 {
            return;
        }
        let Ok(bytes) = axum::body::to_bytes(response.into_body(), HOT_ROUTE_CACHE_MAX_BYTES).await
        else {
            return;
        };
        let caller = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Owner,
            limited: false,
        };
        let raw = crate::tagged::tag_raw(&caller, &bytes);
        let etag = crate::tagged::hex16(&raw);
        let exact_digest = crate::tagged::ExactDigest(raw);
        let after_limits = app.limits.version();
        let quota_content_epoch = app.snapshot_cache.quota_content_epoch();
        let filled_at_ms = app.clock.now_ms();
        if app.snapshot_cache.mutation_epoch.load(Ordering::Acquire) == key.mutation_epoch
            && app.fleet.directory_epoch() == key.directory_epoch
            && app.models.generation() == key.models_generation
        {
            spawn_persist_model_options_disk(&app, &key, filled_at_ms, &bytes);
            store_hot_route(
                &app.snapshot_cache,
                CachedHotRoute {
                    key,
                    limits_version: after_limits,
                    quota_content_epoch,
                    from_disk: false,
                    directory: Arc::downgrade(&directory),
                    availability_quota: Arc::downgrade(&availability_quota),
                    etag: etag.clone(),
                    exact_digest,
                    body: bytes.clone(),
                    cached_at_ms: filled_at_ms,
                    ttl_ms: MODEL_OPTIONS_TTL_MS,
                },
            );
        }
        let _ = notify_tx.send((etag, exact_digest, bytes));
    });
    Some(notify_rx)
}

fn claude_config_dir(home: &std::path::Path) -> std::path::PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"))
}

fn push_quota_auth_stamps(
    home: &std::path::Path,
    stamps: &mut Vec<Option<crate::owner::FileStamp>>,
) -> Option<()> {
    let mut push = |path: Option<&std::path::Path>| -> Option<()> {
        stamps.push(crate::owner::FileStamp::snapshot_stamp(path)?);
        Some(())
    };
    let claude_dir = claude_config_dir(home);
    let claude_named = std::env::var_os("CLAUDE_CONFIG_FILE")
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from);
    push(claude_named.as_deref())?;
    push(Some(&claude_dir.join(".claude.json")))?;
    let claude_parent_json = claude_dir.parent().map(|p| p.join(".claude.json"));
    push(claude_parent_json.as_deref())?;
    push(Some(&claude_dir.join("profiles/.current_profile")))?;
    push(Some(&claude_dir.join(".credentials.json")))?;
    let codex_dir = crate::past::codex_home(home);
    push(Some(&codex_dir.join("auth.json")))?;
    Some(())
}

fn quota_auth_stamps() -> Option<Vec<Option<crate::owner::FileStamp>>> {
    let home = crate::config::home();
    let mut stamps = Vec::with_capacity(6);
    push_quota_auth_stamps(&home, &mut stamps)?;
    Some(stamps)
}

fn faces_dir_stamps(app: &App) -> Option<(Option<DirStamp>, Option<DirStamp>)> {
    let Some(root) = app.config.static_dir.as_deref() else {
        return Some((None, None));
    };
    let avatars = dir_stamp_if_quiet(&root.join("avatars"))?;
    let janitors = dir_stamp_if_quiet(&root.join("janitor-avatars"))?;
    Some((avatars, janitors))
}

fn push_stamp(
    stamps: &mut Vec<Option<crate::owner::FileStamp>>,
    path: Option<&std::path::Path>,
) -> Option<()> {
    stamps.push(crate::owner::FileStamp::snapshot_stamp(path)?);
    Some(())
}

fn hot_route_stamps(app: &App, kind: HotRouteKind) -> Option<Vec<Option<crate::owner::FileStamp>>> {
    let home = crate::config::home();
    let mut stamps = Vec::with_capacity(12);
    let opencode_auth = home.join(".local/share/opencode/auth.json");
    let opencode_models = home.join(".cache/opencode/models.json");
    let opencode_cfg = home.join(".config/opencode/opencode.json");
    match kind {
        HotRouteKind::ModelOptions => {
            let codex_cfg = crate::past::codex_home(&home).join("config.toml");
            let host_cfg = crate::config::host_config_file();
            push_quota_auth_stamps(&home, &mut stamps)?;
            push_stamp(&mut stamps, Some(&codex_cfg))?;
            push_stamp(&mut stamps, Some(&opencode_auth))?;
            push_stamp(&mut stamps, Some(&opencode_models))?;
            push_stamp(&mut stamps, Some(&opencode_cfg))?;
            push_stamp(&mut stamps, host_cfg.as_deref())?;
            push_stamp(&mut stamps, app.config.speech_keys.as_deref())?;
        }
        HotRouteKind::HarnessProviders => {
            let host_cfg = crate::config::host_config_file();
            push_stamp(&mut stamps, Some(&opencode_auth))?;
            push_stamp(&mut stamps, Some(&opencode_models))?;
            push_stamp(&mut stamps, Some(&opencode_cfg))?;
            push_stamp(&mut stamps, host_cfg.as_deref())?;
        }
        HotRouteKind::BackendUsage => {
            push_stamp(&mut stamps, Some(&opencode_auth))?;
            push_quota_auth_stamps(&home, &mut stamps)?;
        }
    }
    Some(stamps)
}

fn query_asks_refresh(query: &str) -> bool {
    url::form_urlencoded::parse(query.as_bytes()).any(|(k, v)| {
        k == "refresh" && matches!(v.to_ascii_lowercase().as_str(), "1" | "yes" | "true")
    })
}

fn header_values_match_etag(values: &[HeaderValue], tag: &str) -> bool {
    values
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|held| crate::tagged::matches(held, tag))
}

async fn scoped_snapshot_cache(
    app: App,
    principal: Principal,
    request: Request,
    next: Next,
) -> Response {
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let Ok(reader) =
        crate::bound_privacy::reader_of(&app, Some(&principal), request.headers()).await
    else {
        return next.run(request).await;
    };
    if reader == crate::bound_privacy::Reader::Owner {
        return next.run(request).await;
    }
    let caller = crate::tagged::Caller { reader, limited };
    let without_archived = request.uri().query().is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .any(|(k, v)| k == "include_archived" && (v == "0" || v.eq_ignore_ascii_case("false")))
    });
    let held_etags: Vec<HeaderValue> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    if let Some(probe) = snapshot_cache_key(&app, &directory, without_archived, limited).await
        && probe.quota_ready
        && let Some((etag, exact_digest, body)) =
            lookup_scoped_snapshot(&app, &caller, &probe, &directory, now_ms)
    {
        if header_values_match_etag(&held_etags, &etag) {
            return crate::tagged::not_modified(&etag);
        }
        return cached_snapshot_response(&etag, exact_digest, body);
    }
    let _fill = app.snapshot_cache.scoped_snapshot_fill.lock().await;
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    let mut cache_probe = snapshot_cache_key(&app, &directory, without_archived, limited).await;
    if let Some(probe) = &mut cache_probe {
        if !probe.quota_ready {
            let limits_before = app.limits.version();
            let quota = Arc::new(crate::quota::rows(&app).await);
            let limits_after = app.limits.version();
            if let Some(ep) =
                app.snapshot_cache
                    .record_quota_rows(quota, limits_before, limits_after)
            {
                probe.key.quota_epoch = ep;
                probe.quota_ready = true;
            }
        }
        if probe.quota_ready
            && let Some((etag, exact_digest, body)) =
                lookup_scoped_snapshot(&app, &caller, probe, &directory, now_ms)
        {
            if header_values_match_etag(&held_etags, &etag) {
                return crate::tagged::not_modified(&etag);
            }
            return cached_snapshot_response(&etag, exact_digest, body);
        }
    }
    let miss_views_and_alive = cache_probe
        .is_some()
        .then(|| collect_views_and_alive(&directory, now_ms));
    let mut response = next.run(request).await;
    let hint = response.extensions_mut().remove::<SnapshotCacheHint>();
    if response.status() != StatusCode::OK
        || response.headers().contains_key(header::ETAG)
        || response.extensions().get::<crate::tagged::Caller>() != Some(&caller)
    {
        return response;
    }
    let (Some(mut probe), Some((views, alive_hash)), Some(hint)) =
        (cache_probe, miss_views_and_alive, hint)
    else {
        return response;
    };
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let hashed = bytes.clone();
    let caller_for_hash = caller.clone();
    let Some((etag, exact_digest)) = crate::packed::run_heavy(move || {
        let raw = crate::tagged::tag_raw(&caller_for_hash, &hashed);
        (crate::tagged::hex16(&raw), crate::tagged::ExactDigest(raw))
    })
    .await
    else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    if hint.ttl_ms > 0
        && let Some(quota_epoch) = hint.quota_epoch
        && Arc::ptr_eq(&hint.directory, &directory)
        && app.limits.version() == hint.limits_after
        && app.fleet.directory_epoch() == probe.key.directory_epoch
        && (!app.config.contact_pictures
            || app.fleet.computer_jobs_epoch() == probe.key.computer_jobs_epoch)
        && (directory.janitors.is_empty()
            || app.fleet.janitors_kept_epoch() == probe.key.janitors_kept_epoch)
    {
        probe.key.quota_epoch = quota_epoch;
        store_scoped_snapshot(
            &app.snapshot_cache,
            ScopedCachedSnapshot {
                caller,
                key: probe.key,
                directory: Arc::downgrade(&directory),
                availability_quota: Arc::downgrade(&probe.availability_quota),
                cartesia_voices: probe.cartesia_voices.as_ref().map(Arc::downgrade),
                views,
                alive_hash,
                etag: etag.clone(),
                exact_digest,
                body: bytes.clone(),
                cached_at_ms: hint.cached_at_ms,
                ttl_ms: hint.ttl_ms,
            },
        );
    }
    if header_values_match_etag(&held_etags, &etag) {
        return crate::tagged::not_modified(&etag);
    }
    cached_snapshot_response(&etag, exact_digest, bytes)
}

async fn scoped_artifacts_cache(
    app: App,
    principal: Principal,
    request: Request,
    next: Next,
) -> Response {
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let Ok(reader) =
        crate::bound_privacy::reader_of(&app, Some(&principal), request.headers()).await
    else {
        return next.run(request).await;
    };
    if reader == crate::bound_privacy::Reader::Owner {
        return next.run(request).await;
    }
    let query_str = request.uri().query().unwrap_or("");
    let Some(key) = library::parse_artifacts_cache_key(query_str, &app, request.headers(), limited)
    else {
        return next.run(request).await;
    };
    let caller = crate::tagged::Caller { reader, limited };
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    if let Some(response) =
        library::lookup_scoped_artifacts(&app, &caller, &key, &directory, request.headers(), now_ms)
    {
        return response;
    }
    let held_etags: Vec<HeaderValue> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();
    let _fill = app.library_cache.scoped_artifacts_fill.lock().await;
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    if let Some(response) =
        library::lookup_scoped_artifacts(&app, &caller, &key, &directory, request.headers(), now_ms)
    {
        return response;
    }
    let mut response = next.run(request).await;
    let hint = response
        .extensions_mut()
        .remove::<library::ArtifactsCacheHint>();
    if response.status() != StatusCode::OK
        || response.headers().contains_key(header::ETAG)
        || response.extensions().get::<crate::tagged::Caller>() != Some(&caller)
    {
        return response;
    }
    let Some(hint) = hint else {
        return response;
    };
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let hashed = bytes.clone();
    let caller_for_hash = caller.clone();
    let Some((etag, exact_digest)) = crate::packed::run_heavy(move || {
        crate::tagged::tag_and_exact_ignoring_clock(&caller_for_hash, &hashed)
    })
    .await
    else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    library::store_scoped_artifacts(
        &app,
        caller,
        key,
        hint,
        etag.clone(),
        exact_digest,
        bytes.clone(),
    );
    if header_values_match_etag(&held_etags, &etag) {
        return crate::tagged::not_modified(&etag);
    }
    library::cached_library_response(Some(&etag), exact_digest, bytes)
}

/// Response cache + weak `ETag` `304` + `ExactDigest` layer for expensive, frequently-polled
/// metadata endpoints (`/agent-model-options`, `/harness-providers`, `/backend-usage`), plus
/// privacy-scoped post-`bound_privacy` caching for non-owner `/agents/snapshot` and `/artifacts`.
/// Invalidates immediately on any state mutation, config/auth file change, `Directory` swap,
/// quota/seat update, or turn usage persistence.
async fn hot_route_cache(State(app): State<App>, request: Request, next: Next) -> Response {
    use axum::body::HttpBody as _;
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    if method != Method::GET && method != Method::HEAD {
        // `/send` never alters model options or harness providers; `/backend-usage` tracks turns
        // directly via `usage::epoch()` and `fleet.kept_epoch()`.
        let mutates_hot_state = !matches!(path.as_str(), "/send" | "/chat-read" | "/select")
            && !path.starts_with("/events/");
        if mutates_hot_state {
            app.snapshot_cache
                .mutation_epoch
                .fetch_add(1, Ordering::Release);
        }
        let response = next.run(request).await;
        if mutates_hot_state {
            app.snapshot_cache
                .mutation_epoch
                .fetch_add(1, Ordering::Release);
        }
        return response;
    }
    if method != Method::GET {
        return next.run(request).await;
    }
    if matches!(path.as_str(), "/agents/snapshot" | "/artifacts") {
        let Some(principal) = request.extensions().get::<Principal>().cloned() else {
            return next.run(request).await;
        };
        if is_owner_reader(&principal, request.headers()) {
            return next.run(request).await;
        }
        return if path == "/agents/snapshot" {
            scoped_snapshot_cache(app, principal, request, next).await
        } else {
            scoped_artifacts_cache(app, principal, request, next).await
        };
    }
    let kind = match path.as_str() {
        "/agent-model-options" => HotRouteKind::ModelOptions,
        "/harness-providers" => HotRouteKind::HarnessProviders,
        "/backend-usage" => HotRouteKind::BackendUsage,
        _ => return next.run(request).await,
    };
    let query = request.uri().query().unwrap_or("").to_owned();
    let forced_refresh = kind == HotRouteKind::BackendUsage && query_asks_refresh(&query);
    if forced_refresh {
        app.snapshot_cache
            .hot_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|entry| entry.key.kind != HotRouteKind::BackendUsage);
    }
    let principal = request.extensions().get::<Principal>().cloned();
    let accounts = matches!(
        principal,
        Some(
            Principal::Administrator
                | Principal::Device {
                    scope: Scope::Full,
                    ..
                }
        )
    );
    let transit_running = kind == HotRouteKind::ModelOptions && crate::agent_transit::has_running();
    let stamps = if forced_refresh || transit_running {
        None
    } else {
        hot_route_stamps(&app, kind)
    };
    let directory = app.fleet.directory();
    let availability_quota = Arc::clone(&app.hub.availability_quota.borrow());
    let mutation_epoch = app.snapshot_cache.mutation_epoch.load(Ordering::Acquire);
    let directory_epoch = app.fleet.directory_epoch();
    let usage_epoch = if kind == HotRouteKind::BackendUsage {
        crate::usage::epoch()
    } else {
        0
    };
    let kept_epoch = if kind == HotRouteKind::BackendUsage {
        app.fleet.kept_epoch()
    } else {
        0
    };
    let cache_key = stamps.map(|stamps| HotRouteKey {
        kind,
        query,
        accounts: kind == HotRouteKind::BackendUsage && accounts,
        mutation_epoch,
        directory_epoch,
        seats_told: if kind == HotRouteKind::HarnessProviders {
            false
        } else {
            app.seats.told()
        },
        models_generation: if kind == HotRouteKind::ModelOptions {
            app.models.generation()
        } else {
            0
        },
        usage_epoch,
        kept_epoch,
        stamps,
    });
    enum HotLookup {
        Fresh(String, crate::tagged::ExactDigest, axum::body::Bytes),
        StaleModelOptions(String, crate::tagged::ExactDigest, axum::body::Bytes),
        Miss,
    }
    let lookup = |key: &HotRouteKey,
                  directory: &Arc<Directory>,
                  availability_quota: &Arc<crate::quota::Rows>,
                  current_limits: u64,
                  now_ms: i64|
     -> HotLookup {
        let entries = app
            .snapshot_cache
            .hot_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stale: Option<(String, crate::tagged::ExactDigest, axum::body::Bytes)> = None;
        for entry in entries.iter() {
            if entry.key != *key || !weak_arc_eq(&entry.directory, directory) {
                continue;
            }
            if kind == HotRouteKind::BackendUsage
                && !weak_arc_eq(&entry.availability_quota, availability_quota)
            {
                continue;
            }
            let limits_match = match kind {
                HotRouteKind::HarnessProviders => true,
                HotRouteKind::ModelOptions => {
                    entry.limits_version == current_limits
                        || app
                            .snapshot_cache
                            .quota_matches(current_limits, entry.quota_content_epoch)
                }
                HotRouteKind::BackendUsage => entry.limits_version == current_limits,
            };
            if !limits_match {
                if kind == HotRouteKind::ModelOptions && entry.from_disk && stale.is_none() {
                    stale = Some((entry.etag.clone(), entry.exact_digest, entry.body.clone()));
                }
                continue;
            }
            if now_ms >= entry.cached_at_ms && now_ms - entry.cached_at_ms < entry.ttl_ms {
                return HotLookup::Fresh(
                    entry.etag.clone(),
                    entry.exact_digest,
                    entry.body.clone(),
                );
            }
            if kind == HotRouteKind::ModelOptions && stale.is_none() {
                stale = Some((entry.etag.clone(), entry.exact_digest, entry.body.clone()));
            }
        }
        match stale {
            Some((etag, exact_digest, body)) => {
                HotLookup::StaleModelOptions(etag, exact_digest, body)
            }
            None => HotLookup::Miss,
        }
    };
    if let Some(key) = &cache_key {
        let now_ms = app.clock.now_ms();
        let current_limits = app.limits.version();
        match lookup(key, &directory, &availability_quota, current_limits, now_ms) {
            HotLookup::Fresh(etag, exact_digest, body) => {
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            HotLookup::StaleModelOptions(etag, exact_digest, body) => {
                spawn_model_options_refresh(
                    app.clone(),
                    key.clone(),
                    Arc::clone(&directory),
                    Arc::clone(&availability_quota),
                );
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            HotLookup::Miss => {}
        }
    }
    // Singleflight per hot route kind so concurrent cold callers coalesce instead of stampeding.
    let fill_lock = match kind {
        HotRouteKind::ModelOptions => &app.snapshot_cache.model_options_fill,
        HotRouteKind::HarnessProviders => &app.snapshot_cache.harness_providers_fill,
        HotRouteKind::BackendUsage => &app.snapshot_cache.backend_usage_fill,
    };
    let fill_guard = fill_lock.lock().await;
    if let Some(key) = &cache_key {
        let now_ms = app.clock.now_ms();
        let current_limits = app.limits.version();
        match lookup(key, &directory, &availability_quota, current_limits, now_ms) {
            HotLookup::Fresh(etag, exact_digest, body) => {
                drop(fill_guard);
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            HotLookup::StaleModelOptions(etag, exact_digest, body) => {
                drop(fill_guard);
                spawn_model_options_refresh(
                    app.clone(),
                    key.clone(),
                    Arc::clone(&directory),
                    Arc::clone(&availability_quota),
                );
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            HotLookup::Miss => {}
        }
        // Cold-boot persistent disk cache for default `/agent-model-options`: serve immediately
        // when all auth/config/env/contract stamps match and revalidate in the background if aged.
        if kind == HotRouteKind::ModelOptions
            && !forced_refresh
            && key.query.is_empty()
            && !app
                .snapshot_cache
                .model_options_disk_loaded
                .swap(true, Ordering::AcqRel)
            && let Some(path) = model_options_disk_path(&app)
        {
            let expected_version = app.config.deployed_version.clone();
            let expected_seats = key.seats_told;
            let expected_keeps_sign_in = crate::logins::sign_in::keeps(&app);
            let expected_sig = model_options_disk_sig(&key.stamps);
            let loaded = crate::packed::run_heavy(move || {
                read_model_options_disk(
                    &path,
                    HOST_CONTRACT,
                    &expected_version,
                    expected_seats,
                    expected_keeps_sign_in,
                    &expected_sig,
                )
            })
            .await
            .flatten();
            if let Some((bytes, saved_at_ms)) = loaded {
                let caller = crate::tagged::Caller {
                    reader: crate::bound_privacy::Reader::Owner,
                    limited: false,
                };
                let raw = crate::tagged::tag_raw(&caller, &bytes);
                let etag = crate::tagged::hex16(&raw);
                let exact_digest = crate::tagged::ExactDigest(raw);
                let current_limits = app.limits.version();
                let quota_content_epoch = app.snapshot_cache.quota_content_epoch();
                store_hot_route(
                    &app.snapshot_cache,
                    CachedHotRoute {
                        key: key.clone(),
                        limits_version: current_limits,
                        quota_content_epoch,
                        from_disk: true,
                        directory: Arc::downgrade(&directory),
                        availability_quota: Arc::downgrade(&availability_quota),
                        etag: etag.clone(),
                        exact_digest,
                        body: bytes.clone(),
                        cached_at_ms: saved_at_ms,
                        ttl_ms: MODEL_OPTIONS_TTL_MS,
                    },
                );
                drop(fill_guard);
                let is_fresh = now_ms >= saved_at_ms && now_ms - saved_at_ms < MODEL_OPTIONS_TTL_MS;
                if !is_fresh {
                    spawn_model_options_refresh(
                        app.clone(),
                        key.clone(),
                        Arc::clone(&directory),
                        Arc::clone(&availability_quota),
                    );
                }
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, bytes);
            }
        }
        // Cold miss with no disk cache yet for default `/agent-model-options`: kick off full live
        // CLI discovery in the background and wait up to `MODEL_OPTIONS_COLD_WAIT`. Fast local/test
        // probes finish well within the window and return live discovery immediately; slow external
        // CLIs continue in the background while we return an immediate baseline catalogue.
        if kind == HotRouteKind::ModelOptions && !forced_refresh && key.query.is_empty() {
            if let Some(rx) = spawn_model_options_refresh_notify(
                app.clone(),
                key.clone(),
                Arc::clone(&directory),
                Arc::clone(&availability_quota),
            ) && let Ok(Ok((etag, exact_digest, bytes))) =
                tokio::time::timeout(MODEL_OPTIONS_COLD_WAIT, rx).await
            {
                drop(fill_guard);
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, bytes);
            }
            let fallback = crate::models::told_fast_fallback(&app).await;
            if let Ok(serialized) = serde_json::to_vec(&fallback)
                && serialized.len() <= HOT_ROUTE_CACHE_MAX_BYTES
            {
                let bytes = axum::body::Bytes::from(serialized);
                let caller = crate::tagged::Caller {
                    reader: crate::bound_privacy::Reader::Owner,
                    limited: false,
                };
                let raw = crate::tagged::tag_raw(&caller, &bytes);
                let etag = crate::tagged::hex16(&raw);
                let exact_digest = crate::tagged::ExactDigest(raw);
                let current_limits = app.limits.version();
                let quota_content_epoch = app.snapshot_cache.quota_content_epoch();
                let filled_at_ms = app.clock.now_ms();
                if app.snapshot_cache.mutation_epoch.load(Ordering::Acquire) == key.mutation_epoch
                    && app.fleet.directory_epoch() == key.directory_epoch
                    && app.models.generation() == key.models_generation
                {
                    // Store with `ttl_ms: 0` and `from_disk: true` (never persisted to disk) so
                    // follow-up requests hit RAM immediately via `StaleModelOptions` while the
                    // background live probe finishes and replaces this entry with full CLI results.
                    store_hot_route(
                        &app.snapshot_cache,
                        CachedHotRoute {
                            key: key.clone(),
                            limits_version: current_limits,
                            quota_content_epoch,
                            from_disk: true,
                            directory: Arc::downgrade(&directory),
                            availability_quota: Arc::downgrade(&availability_quota),
                            etag: etag.clone(),
                            exact_digest,
                            body: bytes.clone(),
                            cached_at_ms: filled_at_ms,
                            ttl_ms: 0,
                        },
                    );
                }
                drop(fill_guard);
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, bytes);
            }
        }
    }
    let _fill_guard = fill_guard;
    let held_if_none_match: Vec<String> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_owned))
        .collect();
    let response = next.run(request).await;
    if response.status() != StatusCode::OK {
        return response;
    }
    let Some(size) = response.body().size_hint().exact() else {
        return response;
    };
    if size > HOT_ROUTE_CACHE_MAX_BYTES as u64 {
        return response;
    }
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, HOT_ROUTE_CACHE_MAX_BYTES).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    // Never freeze an active OAuth sign-in polling response.
    if kind == HotRouteKind::HarnessProviders
        && find_subslice(&bytes, b"\"status\":\"running\"").is_some()
    {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    }
    let caller = crate::tagged::Caller {
        reader: crate::bound_privacy::Reader::Owner,
        limited: kind == HotRouteKind::BackendUsage && !accounts,
    };
    let (etag, exact_digest) = if kind == HotRouteKind::BackendUsage {
        let tag = tag_ignoring_json_fields(&caller, &bytes, &[b"\"observed_at\":"]);
        (tag, crate::tagged::body_exact_digest(&bytes))
    } else {
        let raw = crate::tagged::tag_raw(&caller, &bytes);
        (crate::tagged::hex16(&raw), crate::tagged::ExactDigest(raw))
    };
    let filled_at_ms = app.clock.now_ms();
    let after_limits = app.limits.version();
    let quota_content_epoch = app.snapshot_cache.quota_content_epoch();
    if let Some(key) = cache_key {
        let ttl_ms = match kind {
            HotRouteKind::ModelOptions => MODEL_OPTIONS_TTL_MS,
            HotRouteKind::HarnessProviders => HARNESS_PROVIDERS_TTL_MS,
            HotRouteKind::BackendUsage => backend_usage_ttl_ms(&bytes, filled_at_ms),
        };
        let still_clean = ttl_ms > 0
            && app.snapshot_cache.mutation_epoch.load(Ordering::Acquire) == mutation_epoch
            && app.fleet.directory_epoch() == directory_epoch
            && (kind != HotRouteKind::ModelOptions
                || app.models.generation() == key.models_generation)
            && (kind != HotRouteKind::BackendUsage
                || (crate::usage::epoch() == usage_epoch
                    && app.fleet.kept_epoch() == kept_epoch
                    && has_empty_limit_events(&bytes)));
        if still_clean {
            if kind == HotRouteKind::ModelOptions {
                spawn_persist_model_options_disk(&app, &key, filled_at_ms, &bytes);
            }
            store_hot_route(
                &app.snapshot_cache,
                CachedHotRoute {
                    key,
                    limits_version: after_limits,
                    quota_content_epoch,
                    from_disk: false,
                    directory: Arc::downgrade(&directory),
                    availability_quota: Arc::downgrade(&availability_quota),
                    etag: etag.clone(),
                    exact_digest,
                    body: bytes.clone(),
                    cached_at_ms: filled_at_ms,
                    ttl_ms,
                },
            );
        }
    }
    if held_if_none_match
        .iter()
        .any(|held| crate::tagged::matches(held, &etag))
    {
        return crate::tagged::not_modified(&etag);
    }
    cached_snapshot_response(&etag, exact_digest, bytes)
}

fn cached_snapshot_response(
    etag: &str,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
) -> Response {
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, crate::tagged::KEEP)
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    if let Ok(value) = HeaderValue::from_str(&format!("W/\"{etag}\"")) {
        response.headers_mut().insert(header::ETAG, value);
    }
    response.extensions_mut().insert(exact_digest);
    response
}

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
        .route("/turn-queue", get(queue))
        .route("/live", get(shown))
        .route("/turn-queue/resume", post(resume))
        .route("/turn-queue/{id}", delete(take_back).put(reword))
        .route("/turn-queue/{id}/send", post(send_by_hand))
        .route("/turn-queue/{id}/steer", post(steer_waiting))
        .route("/turn-queue/{id}/take-over", post(take_over))
        .route("/pairing/identity", get(pairing_identity))
        .route("/pairing/exchange", post(pairing_exchange))
        .route("/pairing/issue", post(pairing_issue))
        .route("/paired-devices", get(paired_devices))
        .route("/paired-devices/revoke", post(revoke_device))
        .route("/background-jobs", get(background_jobs))
        .route(
            "/background-jobs/{job_id}",
            get(background_job).delete(cancel_background_job),
        )
        .route("/tools/run", post(run_tool))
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
        .merge(crate::janitors::routes())
        .merge(crate::router::routes())
        .merge(crate::past::routes())
        .merge(crate::connector::routes())
        .merge(crate::personas::routes())
        .merge(crate::portrait_generation::routes())
        .merge(crate::managed_skills::routes())
        .merge(crate::contacts::routes())
        .merge(crate::dashboards::routes())
        .merge(crate::intentions::routes())
        .merge(crate::places::routes())
        .merge(crate::oracle::routes())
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

// ---- who may ask ----------------------------------------------------------------------------

/// The token in an `Authorization` header: what follows the word `Bearer`, in any case.
fn bearer(given: &str) -> Option<&str> {
    let given = python::strip(given);
    let word = given.get(..7)?;
    word.eq_ignore_ascii_case("bearer ")
        .then(|| python::strip(&given[7..]))
}

/// The token in the cookie a page of this Host keeps it in.
fn cookie(cookies: &str) -> Option<&str> {
    let mut cookies = cookies.split(';');
    let token = cookies.find_map(|cookie| cookie.trim().strip_prefix("claude_pwa_token="));
    token.map(str::trim)
}

/// Whether two tokens are the same, in a time that does not depend on where they differ.
fn same_token(presented: &str, expected: &str) -> bool {
    let (a, b) = (presented.as_bytes(), expected.as_bytes());
    let mut different = a.len() ^ b.len();
    for (index, byte) in b.iter().enumerate() {
        different |= usize::from(byte ^ a.get(index).copied().unwrap_or(0));
    }
    different == 0
}

/// Who is asking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    /// The Host's own token, presented from this machine; or anyone, on a Host that has none.
    Administrator,
    Device {
        device_id: String,
        scope: Scope,
    },
    /// One of an agent's own tools, with the token its turn was given, from this machine.
    Tools,
}

impl Principal {
    /// An agent's token is never a user's request, even when no turn was named.
    pub(crate) fn is_agent_request(&self, headers: &HeaderMap) -> bool {
        *self == Self::Tools || crate::coordination::from_an_agent(headers)
    }
}

/// The signed turn a request using the tools token presents, when it names one.
#[derive(Clone)]
struct ToolCaller {
    agent_id: String,
    turn: u64,
}

/// Where the token a request was let in by was found (the Python Host's
/// `_request_auth_source`): nowhere on a Host that has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presented {
    Nowhere,
    Header,
    Cookie,
    Address,
}

/// Who a request comes from, as the chat a client last opened is kept under: a device by
/// its id, the administrator by that word on a Host that has a token; nobody else (the
/// Python Host's `_request_principal`).
pub(crate) fn principal_name(app: &App, principal: &Principal) -> String {
    match principal {
        Principal::Administrator if !app.config.auth_token.is_empty() => "administrator".into(),
        Principal::Device { device_id, .. } => device_id.clone(),
        _ => String::new(),
    }
}

/// The kind of record the chat each client last opened is kept as: the Host's own note
/// about one client, read by that client's next recording and by nothing else. No setting:
/// it is published to nobody.
pub(crate) const OPENED: &str = "client-chat";

/// Keeps the chat a client opened, for the recordings it makes (`clarp_kernel::heard`
/// `client_chat`), under the digest of who it is. What cannot be kept loses nothing but
/// this, and is said.
pub(crate) async fn opened_by(app: &App, principal: &Principal, session: &str) {
    let who = principal_name(app, principal);
    if who.is_empty() || session.is_empty() {
        return;
    }
    let kept = clarp_kernel::heard::client_chat_kept(session, app.clock.now_ms());
    let key = clarp_kernel::heard::client_chat_key(&who);
    if let Err(why) = app.fleet.keep(OPENED, key, Some(kept.into_bytes())).await {
        eprintln!(
            "clarp-host: the chat a client opened could not be kept: {}",
            why.0
        );
    }
}

/// The chat a client last opened, as it was kept: nothing where it opened none, or where
/// what was kept cannot be read (and that is said).
pub(crate) async fn last_opened(app: &App, who: &str) -> String {
    if who.is_empty() {
        return String::new();
    }
    let key = clarp_kernel::heard::client_chat_key(who);
    match app.fleet.kept_book(OPENED, key).await {
        Ok(kept) => {
            let text = kept.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
            clarp_kernel::heard::client_chat(text.as_deref(), app.clock.now_ms())
        }
        Err(why) => {
            eprintln!(
                "clarp-host: the chat a client opened could not be read: {}",
                why.0
            );
            String::new()
        }
    }
}

/// A device can check the Host's identity and exchange a code before it has a token.
const EXCHANGE: &str = "/pairing/exchange";
const PAIRING_IDENTITY: &str = "/pairing/identity";
/// And the pictures this Host ships, which anybody may fetch: an address of one is put
/// where no token goes (a notification, a page), as on the Python Host.
const PICTURES: &str = "/static/";
/// And the picture an agent has of its own, by an address this Host signed for a day: what
/// a push carries, for a phone that shows the notification without the app's token.
const SIGNED_PICTURES: &str = "/notification-avatars/";

/// Whether a request is one of the Oracle's: `/oracle` and what is under it, read or done.
fn of_the_oracle(request: &Request, path: &str) -> bool {
    let method = request.method();
    let read_or_done = method == Method::GET || method == Method::POST;
    read_or_done && (path == "/oracle" || path.starts_with("/oracle/"))
}

/// Whether this caller is kept from this request by its device scope.
fn out_of_scope(principal: &Principal, method: &Method, path: &str) -> bool {
    // An agent's own tools are asked for from this machine, with the token a turn was given
    // or the administrator's. No device asks for them.
    if path.starts_with("/tools/") {
        return !matches!(principal, Principal::Administrator | Principal::Tools);
    }
    let Principal::Device {
        scope: Scope::Limited,
        ..
    } = principal
    else {
        return false;
    };
    // A request for a head is answered as a read.
    let method = if method == Method::HEAD {
        "GET"
    } else {
        method.as_str()
    };
    clarp_kernel::devices::limited_refused(method, path)
}

/// A request's headers as the rules of trust read them: each as it was sent, a value byte
/// for byte.
pub(crate) fn headers_of(headers: &HeaderMap) -> Vec<(String, String)> {
    let headers = headers.iter().map(|(name, value)| {
        let value = value.as_bytes().iter().map(|byte| char::from(*byte));
        (name.as_str().to_string(), value.collect())
    });
    headers.collect()
}

/// Whether a request is local without allocating header vectors on the hot path.
fn is_local_request(request: &Request) -> bool {
    let Some(ConnectInfo(peer)) = request.extensions().get::<ConnectInfo<SocketAddr>>() else {
        return false;
    };
    trust::local_request_ip(
        peer.ip(),
        request
            .headers()
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_bytes())),
    )
}

/// Whose failure a failed authentication (or rate-limited public read) belongs to; computed
/// lazily only when needed instead of on every authenticated request.
fn failure_source_of(request: &Request) -> String {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0.ip());
    let xff = request
        .headers()
        .get("x-forwarded-for")
        .map(HeaderValue::as_bytes);
    trust::failure_source_ip(peer, xff)
}

/// Who is asking, by the token the request carries: in its header, in its cookie, or, from
/// this machine, in its address.
fn who(
    app: &App,
    request: &Request,
    local: bool,
    header_only: bool,
) -> Option<(Principal, Presented)> {
    let expected = &app.config.auth_token;
    if expected.is_empty() {
        // A Host without a token is open to this machine, and to nobody else.
        return local.then_some((Principal::Administrator, Presented::Nowhere));
    }
    let known = |token: &str| -> Option<Principal> {
        // The primary and tool tokens are local. An administrator alias can also
        // authenticate a proxied request. Address tokens still require locality below.
        if same_token(token, expected) {
            return local.then_some(Principal::Administrator);
        }
        if app
            .config
            .administrator_aliases()
            .iter()
            .any(|alias| same_token(token, alias))
        {
            return Some(Principal::Administrator);
        }
        if local && same_token(token, &crate::tool_token(expected)) {
            return Some(Principal::Tools);
        }
        let directory = app.fleet.directory();
        let device = directory.device(token)?;
        Some(Principal::Device {
            device_id: device.device_id.clone(),
            scope: device.scope,
        })
    };
    let headers = request.headers();
    let text = |name| headers.get(name).and_then(|value| value.to_str().ok());
    if let Some(principal) = text(header::AUTHORIZATION).and_then(bearer).and_then(known) {
        return Some((principal, Presented::Header));
    }
    if header_only {
        return None;
    }
    if let Some(principal) = text(header::COOKIE).and_then(cookie).and_then(known) {
        return Some((principal, Presented::Cookie));
    }
    // A token in an address is written into logs and histories on its way: it is taken
    // only where there is no way.
    if !local {
        return None;
    }
    let mut pairs = request.uri().query()?.split('&');
    let principal = pairs.find_map(|pair| known(pair.strip_prefix("token=")?.trim()))?;
    Some((principal, Presented::Address))
}

/// How a request the administrator's token let in stands for the lines that name who still
/// uses it (`owner_token_log`): the Host's own token (not an alias), in the header.
fn owner_token_seen(
    app: &App,
    request: &Request,
    presented: Presented,
) -> crate::owner_token_log::Seen {
    let headers = request.headers();
    let in_header = presented == Presented::Header
        && headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(bearer)
            .is_some_and(|token| same_token(token, &app.config.auth_token));
    crate::owner_token_log::seen(headers, in_header)
}

async fn authorize(State(app): State<App>, mut request: Request, next: Next) -> Response {
    // Scope is decided on the raw path before route parameters are decoded.
    let path = request.uri().path().to_string();
    let origins = &app.config.web_read_origins;
    if request.method() == Method::OPTIONS {
        return crate::cross_origin::preflight(&path, request.headers(), origins);
    }
    let picture = path.starts_with(PICTURES) || path.starts_with(SIGNED_PICTURES);
    let read = request.method() == Method::GET;
    let open = path == EXCHANGE
        || (read && (path == PAIRING_IDENTITY || picture || crate::web_app::public_root(&path)));
    let local = is_local_request(&request);
    let listed = crate::cross_origin::from_listed_origin(request.headers(), origins);
    let origin = if read && crate::cross_origin::read_path(&path) {
        crate::cross_origin::response_origin(request.headers(), origins)
    } else {
        None
    };
    let mut device = None;
    let mut response = if open {
        let source = failure_source_of(&request);
        request.extensions_mut().insert(Asker { source });
        next.run(request).await
    } else {
        match who(&app, &request, local && !listed, listed) {
            None => {
                let source = failure_source_of(&request);
                let too_many = app
                    .door
                    .refused(&source, "too many authentication failures");
                too_many.unwrap_or_else(|| {
                    ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized").into_response()
                })
            }
            // A Host without a token is open to whoever is on its machine, and nobody there
            // has said who they are: the Oracle, which speaks for its user, is not for that.
            Some(_) if app.config.auth_token.is_empty() && of_the_oracle(&request, &path) => {
                let why = "Oracle requires authenticated full-device access";
                ApiError::new(StatusCode::UNAUTHORIZED, why).into_response()
            }
            Some((principal, _)) if out_of_scope(&principal, request.method(), &path) => {
                let why = if path == "/agent-moved" {
                    "full device access required"
                } else {
                    clarp_kernel::devices::LIMITED_REFUSAL
                };
                ApiError::new(StatusCode::FORBIDDEN, why).into_response()
            }
            Some((principal, presented)) => {
                if let Principal::Device { device_id, .. } = &principal {
                    let startup_endpoint = (read && path == "/server-info")
                        || (request.method() == Method::POST && path == "/devices");
                    app.experience.device_request(
                        device_id,
                        request.headers(),
                        startup_endpoint,
                        app.clock.now_ms(),
                    );
                    device = Some(device_id.clone());
                }
                if principal == Principal::Administrator && !app.config.auth_token.is_empty() {
                    let seen = owner_token_seen(&app, &request, presented);
                    request.extensions_mut().insert(seen);
                    // A tool call is written with its tool and verb where it is answered.
                    if path != "/tools/run" && seen != crate::owner_token_log::Seen::Other {
                        let peer = request.extensions().get::<ConnectInfo<SocketAddr>>();
                        let peer = peer.map(|peer| peer.0);
                        let method = request.method().to_string();
                        let port = app.config.listen.port();
                        // The router's own route, never the raw path: a path may carry what a
                        // caller put in it, a token too.
                        let written = request.extensions().get::<MatchedPath>().map_or_else(
                            || "/unmatched".to_owned(),
                            |route| route.as_str().to_owned(),
                        );
                        // The program a caller says it is tells pollers of one route apart.
                        let agent = request
                            .headers()
                            .get(header::USER_AGENT)
                            .and_then(|agent| agent.to_str().ok())
                            .unwrap_or_default()
                            .chars()
                            .take(120)
                            .collect::<String>();
                        tokio::task::spawn_blocking(move || {
                            if let Some(line) = crate::owner_token_log::route_line(
                                seen, &method, &written, &agent, peer, port,
                            ) {
                                eprintln!("{line}");
                            }
                        });
                    }
                }
                let audit = if principal == Principal::Tools {
                    let caller = crate::coordination::token_of(&app, turn_of(request.headers()))
                        .await
                        .ok()
                        .flatten()
                        .map(|(agent_id, turn)| ToolCaller { agent_id, turn });
                    if let Some(caller) = &caller {
                        request.extensions_mut().insert(caller.clone());
                    }
                    let route = request.extensions().get::<MatchedPath>().map_or_else(
                        || "/unmatched".to_owned(),
                        |route| route.as_str().to_owned(),
                    );
                    Some((request.method().clone(), route, caller))
                } else {
                    None
                };
                request.extensions_mut().insert(principal);
                request.extensions_mut().insert(presented);
                let response = next.run(request).await;
                if let Some((method, route, caller)) = audit {
                    let who = caller.map_or_else(
                        || "unattributed agent".to_owned(),
                        |caller| format!("agent {} turn {}", caller.agent_id, caller.turn),
                    );
                    eprintln!(
                        "clarp-host: agent token ({who}): {method} {route} -> {}",
                        response.status().as_u16()
                    );
                }
                response
            }
        }
    };
    // A stream of events a device listens to ends when the device may no longer listen.
    let streams = response.headers().get(header::CONTENT_TYPE);
    let streams = streams.is_some_and(|kind| kind.as_bytes().starts_with(b"text/event-stream"));
    if let Some(device_id) = device.filter(|_| streams) {
        response = app.door.until_revoked(device_id, response);
    }
    // What the Host answers is true now and may not be a moment later: nothing keeps it.
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    if let Some(origin) = origin {
        crate::cross_origin::allow(response.headers_mut(), origin);
    }
    response
}

// ---- who the Host is, and who its agents are ------------------------------------------------

async fn server_info(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
) -> Json<Value> {
    let info = json!(identity(&app));
    let info = match principal {
        Principal::Device {
            scope: Scope::Limited,
            ..
        } => clarp_kernel::devices::limited_server_info(info),
        _ => info,
    };
    Json(info)
}

/// `GET /host/start`, this Host's own and the administrator's only: how its start went. How many
/// agents it has, how many are still being opened and how many could not be (their logs stay
/// as they were), and how many records of each kind it keeps and could not read
/// (`kept.rs`). Not the reference's `/server-info` or `/status`, which keep their shape in every
/// state: this is not zero for a moment at every start.
async fn host_start(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, ApiError> {
    if !matches!(principal, Principal::Administrator | Principal::Tools) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "administrator only"));
    }
    let directory = app.fleet.directory();
    let all = directory.members.iter().chain(directory.janitors.iter());
    let (mut agents, mut opening, mut broken) = (0_u64, 0_u64, 0_u64);
    for member in all {
        agents += 1;
        match member.agent.view().broken.as_deref() {
            None => {}
            Some(crate::agent::OPENING) => opening += 1,
            Some(_) => broken += 1,
        }
    }
    Ok(Json(json!({
        // Which run of the Host answers, and how far its start has come (issue 935): an
        // installer holds an install good only once the run it saw answer says `started`.
        "instance": app.hub.epoch(), "stage": app.start.stage().word(),
        "agents": agents, "opening": opening, "broken": broken,
        "left_out": app.fleet.left_out().counts(),
        "not_run": app.fleet.left_out().not_run_counts(),
        "judged_when_read": crate::kept::judged_when_read(),
    })))
}

/// Who this Host is: what `GET /server-info` answers and what a pairing hands the new device.
pub(crate) fn identity(app: &App) -> ServerInfo {
    ServerInfo {
        server_id: app.server_id.clone(),
        previous_server_ids: app.previous_server_ids.clone(),
        name: app.config.name.clone(),
        deployment_mode: "native".to_string(),
        // What an installer stamped this installation with; a Host run from a build has none.
        version: app.config.deployed_version.clone(),
        image_version: Some(std::env::var("CLARP_IMAGE_VERSION").unwrap_or_default()),
        default_cwd: app.config.default_cwd.display().to_string(),
        clarp_version: VERSION.to_string(),
        min_app_version: "1.0".to_string(),
        capabilities: Capabilities {
            version: 1,
            hotseat_providers: crate::seats::providers(app),
            features: features(app)
                .map(|(feature, _)| (*feature).to_string())
                .collect(),
        },
        modules: Some(app.config.modules.manifest()),
        contract: Contract {
            host: HOST_CONTRACT,
            min_ios: MIN_IOS_CONTRACT,
            min_android: Some(1),
            features: features(app)
                .map(|(feature, introduced)| ((*feature).to_string(), *introduced))
                .collect(),
        },
        // Nobody said which app is asking, so nothing is known of whether it fits.
        client: Some(ClientCompatibility {
            status: Compatibility::Unknown,
            platform: Some(String::new()),
            build: Some(String::new()),
            contract: Some(0),
            reason: Some(String::new()),
        }),
        local_connection: Some(LocalConnection {
            enabled: false,
            port: None,
            certificate_sha256: None,
            urls: None,
            service_type: None,
        }),
    }
}

/// The agents an agent made, as its row counts them.
#[derive(Default)]
struct Family {
    children: usize,
    /// The sessions of the helpers among them.
    helper_sessions: Vec<String>,
    /// The helpers that are working, each as its maker's line describes it.
    working: Vec<helpers::Working>,
}

/// What every agent's row says of the agents it made: counted once for a whole list, over
/// every agent of the fleet, whichever agents the list shows. A helper counts as working while
/// it works or a helper below it, at any depth, does (issue 936).
pub(crate) struct Families {
    families: HashMap<String, Family>,
    above: crate::fleet::AboveWork,
}

impl Families {
    pub(crate) fn of(directory: &Directory) -> Self {
        let above = crate::fleet::AboveWork::of(directory);
        Self::counted(directory, |_| true, above)
    }

    /// The family of one agent alone, counted as the whole list counts it: what its own row
    /// says of the agents it made, without looking at any other agent's family.
    pub(crate) fn of_parent(directory: &Directory, parent_id: &str) -> Self {
        let above = crate::fleet::AboveWork::of(directory);
        Self::of_parent_with(directory, parent_id, above)
    }

    /// [`Families::of_parent`] with the walk of who works below whom already made.
    pub(crate) fn of_parent_with(
        directory: &Directory,
        parent_id: &str,
        above: crate::fleet::AboveWork,
    ) -> Self {
        Self::counted(directory, |parent| parent == parent_id, above)
    }

    fn counted(
        directory: &Directory,
        wanted: impl Fn(&str) -> bool,
        above: crate::fleet::AboveWork,
    ) -> Self {
        let mut families: HashMap<String, Family> = HashMap::new();
        for member in &directory.members {
            let record = &member.record;
            let Some(parent) = record
                .parent_agent_id
                .as_ref()
                .filter(|parent| wanted(parent))
            else {
                continue;
            };
            let family = families.entry(parent.clone()).or_default();
            family.children += 1;
            if record.is_helper() {
                family.helper_sessions.push(record.session.clone());
            }
            if above.works(member) {
                let view = member.agent.view();
                // One that works only below itself is at work all the same, and says what it
                // said itself, if anything: what works below it is on its own row.
                let below = above.only_below(member);
                let state = if below {
                    "background".to_string()
                } else {
                    wire::state_name(&wire::state_kind(&view.status))
                };
                // What it says it is doing, or what its state says.
                let said = view.status.label.trim();
                let mut doing = wire::activity(record, &view.status);
                let recovering = doing["phase"] == "account_recovery";
                let mut text = if said.is_empty() && below {
                    String::new()
                } else if said.is_empty() {
                    if view.can_leave_note
                        && crate::hidden_coordination::hides(directory, &record.agent_id)
                        && let Some(headline) =
                            view.working.as_ref().and_then(wire::WorkingWith::headline)
                    {
                        clarp_kernel::hidden_coordination::veil_activity(&mut doing, &headline);
                    }
                    doing["summary"].as_str().unwrap_or("").trim().to_string()
                } else {
                    said.to_string()
                };
                // What a helper bound otherwise than its maker says is not put in its maker's
                // line, which the maker's readers read: its session alone is (issue 819).
                if record.bound() {
                    let maker = directory
                        .members
                        .iter()
                        .chain(&directory.janitors)
                        .find(|member| member.record.agent_id == *parent);
                    if maker
                        .is_none_or(|maker| !crate::bound_privacy::read_with(record, &maker.record))
                    {
                        text.clear();
                    }
                }
                family.working.push(helpers::Working {
                    session: record.session.clone(),
                    text,
                    bucket: helpers::bucket(if recovering { "waiting" } else { &state }),
                });
            }
        }
        Self { families, above }
    }

    /// The helper state the agent is shown in ([`crate::fleet::AboveWork::helper_state`]).
    pub(crate) fn helper_state<'a>(&self, member: &'a Member) -> Option<&'a str> {
        self.above.helper_state(member)
    }

    /// The agents put away that an agent in the list names as the one that made it. A
    /// client that reads the list without them cannot tell such a maker from one that was
    /// removed: this tells them apart.
    fn archived_parents(directory: &Directory) -> Vec<String> {
        let put_away: HashSet<&str> = directory
            .members
            .iter()
            .filter(|member| member.record.archived_at_ms.is_some())
            .map(|member| member.record.agent_id.as_str())
            .collect();
        let named: BTreeSet<String> = directory
            .members
            .iter()
            .filter(|member| member.record.archived_at_ms.is_none())
            .filter_map(|member| member.record.parent_agent_id.clone())
            .filter(|parent| put_away.contains(parent.as_str()))
            .collect();
        named.into_iter().collect()
    }
}

/// How an agent's coordination is shown, as its row says it.
struct OwnLine {
    /// Its coordination is hidden: its newest message is the newest that is not between agents.
    hides: bool,
    choice: Option<clarp_kernel::hidden_coordination::Visibility>,
    visibility: clarp_kernel::hidden_coordination::Visibility,
}

/// The head of an agent's row: what [`wire::summary`] makes of it, with its newest message as
/// its readers may see it (hidden coordination) and its last activity by that message. The
/// snapshot's row ([`agent_row`]) and a chat's preview ([`preview_fields`]) both start here,
/// so the two cannot differ.
fn own_line(directory: &Directory, member: &Member, view: &crate::agent::View) -> (Value, OwnLine) {
    let focused = directory.focus.as_deref() == Some(member.record.agent_id.as_str());
    let (global, choice) =
        crate::hidden_coordination::visibility(directory, &member.record.agent_id);
    let visibility = choice.unwrap_or(global);
    let hides =
        view.can_leave_note && visibility == clarp_kernel::hidden_coordination::Visibility::Hide;
    let newest = if hides {
        view.visible_previews.0.as_ref()
    } else {
        view.newest.as_ref()
    };
    let mut row = wire::summary(
        &member.record,
        &view.status,
        view.backend,
        newest,
        view.ended.as_ref(),
        focused,
    );
    // A turn can start or settle during Transit. Its state clock belongs to the
    // status fields. Rank the chat by the same visible entry that supplied its line.
    row["last_activity"] = json!(newest.map_or(member.record.created_at_ms, |row| {
        row.ts_ms.max(member.record.created_at_ms)
    }));
    (
        row,
        OwnLine {
            hides,
            choice,
            visibility,
        },
    )
}

/// The fields of an agent's snapshot row a chat's preview carries (feature
/// `events_chat_previews`, issues 905 and 913).
#[allow(dead_code)]
pub(crate) const PREVIEW_FIELDS: [&str; 10] = [
    "conversation_id",
    "head_revision",
    "last_message_id",
    "last_message",
    "last_message_preview",
    "busy",
    "latest_state",
    "latest_state_ts",
    "status_text",
    "last_activity",
];

/// A chat's preview: the [`PREVIEW_FIELDS`] of its agent's snapshot row, as that row has them
/// now, computed directly without constructing all ~60 fields of a full snapshot `Value` DOM.
pub(crate) fn preview_fields(directory: &Directory, member: &Member) -> Value {
    let view = member.agent.view();
    let (global, choice) =
        crate::hidden_coordination::visibility(directory, &member.record.agent_id);
    let visibility = choice.unwrap_or(global);
    let hides =
        view.can_leave_note && visibility == clarp_kernel::hidden_coordination::Visibility::Hide;
    let newest = if hides {
        view.visible_previews.0.as_ref()
    } else {
        view.newest.as_ref()
    };
    let (last_message, last_message_preview) = wire::preview_and_parts(newest);
    let (mut latest_state, status_text) = wire::own_state(&view.status);
    let mut status_text = status_text.cloned();
    let families = Families::of_parent(directory, &member.record.agent_id);
    let (_, _, processes, working) = busy_counts(&families, member, &view);
    if !processes.is_empty() || !working.is_empty() {
        let at_work = ["thinking", "tool", "compacting", "background"];
        if !at_work.contains(&latest_state.as_str()) {
            latest_state = "background".to_owned();
        }
        if status_text.is_none() {
            status_text = Some(helpers::work_summary(working, &processes));
        }
    }
    let last_activity = newest.map_or(member.record.created_at_ms, |row| {
        row.ts_ms.max(member.record.created_at_ms)
    });
    json!({
        "conversation_id": wire::conversation_id(&member.record, &view.status),
        "head_revision": view.status.head_revision,
        "last_message_id": newest.map(|row| row.entry.id()).unwrap_or_default(),
        "last_message": last_message,
        "last_message_preview": last_message_preview,
        "busy": view.status.live.is_some(),
        "latest_state": latest_state,
        "latest_state_ts": wire::state_stamp(&member.record, &view.status),
        "status_text": status_text,
        "last_activity": last_activity,
    })
}

/// The shared inputs used to build agent rows for one response.
pub(crate) struct AgentRowContext<'a> {
    pub directory: &'a Directory,
    pub families: &'a Families,
    pub faces: &'a crate::faces::Faces,
    pub owners: &'a toml::Table,
    pub quota: &'a crate::quota::Rows,
    pub forks: &'a crate::conversation_forks::Named,
    pub at: &'a crate::availability::At,
}

/// An agent's row in the snapshot: who it is and what it is doing.
pub(crate) fn agent_row(member: &Member, context: &AgentRowContext<'_>) -> Value {
    let AgentRowContext {
        directory,
        families,
        faces,
        owners,
        quota,
        forks,
        at,
    } = *context;
    let view = member.agent.view();
    let (
        mut row,
        OwnLine {
            hides,
            choice,
            visibility,
        },
    ) = own_line(directory, member, &view);
    wire::mark_stall(&mut row, view.stalled_since);
    wire::mark_stall(&mut row["activity"], view.stalled_since);
    if row["live_activity"].is_object() {
        wire::mark_stall(&mut row["live_activity"], view.stalled_since);
    }
    row["moved"] = json!(view.status.moved);
    row["goal"] = json!(
        view.native_goal
            .as_ref()
            .map(clarp_kernel::agent_goal::Goal::public)
    );
    row["coordination_visibility"] = json!(visibility);
    row["coordination_override"] = json!(choice);
    // Whether the agent may answer through a conversation fork (issue 718, contract 153).
    row["conversation_fork"] = json!(forks.allows(
        &member.record.backend,
        &member.record.agent_id,
        &member.record.session
    ));
    row["chat_view"] = json!(crate::chat_view::preference(
        directory,
        &member.record.agent_id
    ));
    let working = view.working.as_ref();
    let sender = working
        .and_then(wire::WorkingWith::sender)
        .and_then(|(id, _)| {
            directory
                .named(id)
                .map(|known| (id, known.record.persona.as_str()))
        });
    row["working_audience"] = json!(working.map(wire::WorkingWith::audience));
    row["working_with"] = json!(sender.map(|(id, name)| json!({"agent_id": id, "name": name})));
    if hides {
        row["last_completed_message"] = json!(
            view.visible_previews
                .1
                .as_ref()
                .map(wire::preview)
                .unwrap_or_default()
        );
        if working.is_some_and(|with| with.audience() == clarp_kernel::coordination::AGENTS) {
            let headline =
                clarp_kernel::hidden_coordination::working_headline(sender.map(|(_, name)| name));
            clarp_kernel::hidden_coordination::veil_activity(&mut row["activity"], &headline);
            clarp_kernel::hidden_coordination::veil_live(&mut row["live_activity"], &headline);
        }
    }
    // Whether its tool's account is used up, or near a limit with no other seat to take its
    // turn: advice for whoever is about to write to it.
    row["backend_quota"] = quota.of(view.backend, &member.record.model);
    if let Some(meter) = quota.account_quota(view.backend) {
        row["account_quota"] = meter;
    }
    // Whether it can answer now, and if not why and until when (feature `agent_availability`).
    row["availability"] = crate::availability::of_member(member, &view, at);
    if let Some(until) = member.record.active_snoozed_until(at.now_ms) {
        row["snoozed_until"] = json!(until);
    }
    let pending_decision_ids = view.books.artifacts.pending_decision_ids(at.now_ms);
    let pending_decision_count = pending_decision_ids.len();
    if member.record.archived_at_ms.is_none() || pending_decision_count > 0 {
        row["pending_decision_ids"] = json!(pending_decision_ids);
        row["pending_decision_count"] = json!(pending_decision_count);
    }
    // A change of its backend that runs now (feature `agent_backend_transit`), else null.
    row["transit"] = crate::agent_transit::running_of(&member.record.agent_id);
    // The face it is shown with: the picture it has of its own; else, unless it has a
    // symbol, the picture this Host ships for its name, or the one for its tool. And the
    // picture drawn for its name on its model, where there is one and the agent wears no
    // picture of its own: that one is the owner's choice and is never changed under him.
    let record = &member.record;
    let own = record.avatar.as_deref().map(|digest| {
        let version = clarp_kernel::personas::version(digest);
        clarp_kernel::portraits::address(crate::personas::OF_AGENTS, &record.agent_id, version)
    });
    row["avatar_symbol"] = json!(record.avatar_symbol);
    row["model_avatar_url"] = json!(match &own {
        Some(_) => String::new(),
        None => {
            let default = default_model_for_backend(owners, view.backend);
            faces.on_model(&record.persona, view.backend, &record.model, &default)
        }
    });
    row["avatar_url"] = json!(match own {
        Some(own) => own,
        None if record.avatar_symbol.is_empty() => faces.of(&record.persona, view.backend),
        None => String::new(),
    });
    row["helper_state"] = json!(families.helper_state(member));
    busy_with(&mut row, families, member, &view);
    if member.record.archived_at_ms.is_some()
        && let Some(fields) = row.as_object_mut()
    {
        for key in [
            "activity",
            "live_activity",
            "availability",
            "interaction_capabilities",
            "background_jobs",
            "backend_quota",
            "account_quota",
            "schedules",
            "transit",
            "voice_profile",
        ] {
            fields.remove(key);
        }
    }
    row
}

fn busy_counts<'a>(
    families: &'a Families,
    member: &Member,
    view: &crate::agent::View,
) -> (usize, usize, Vec<helpers::Process>, &'a [helpers::Working]) {
    static EMPTY_WORKING: [helpers::Working; 0] = [];
    let family = families.families.get(&member.record.agent_id);
    let (children, helper_sessions, working) = match family {
        Some(family) => (
            family.children,
            family.helper_sessions.as_slice(),
            family.working.as_slice(),
        ),
        None => (0, &[][..], &EMPTY_WORKING[..]),
    };
    let helper_sessions: Vec<&str> = helper_sessions.iter().map(String::as_str).collect();
    let processes: Vec<helpers::Process> = view
        .jobs
        .iter()
        .filter(|job| job.status.is_active())
        .filter(|job| {
            !view.mirrored_provider(&job.id)
                && wire::mirrored_helper(job, &helper_sessions).is_none()
        })
        .map(|job| helpers::Process {
            title: job.title.clone(),
            progress: job.progress_text.clone(),
            active_at_ms: job.progress_at_ms.unwrap_or(job.started_at_ms),
        })
        .collect();
    (children, working.len(), processes, working)
}

fn default_model_for_backend(owners: &toml::Table, backend: &str) -> String {
    let agents_table = owners.get("agents").and_then(toml::Value::as_table);
    match backend {
        "claude" => agents_table
            .and_then(|t| t.get("claude_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        "codex" => agents_table
            .and_then(|t| t.get("codex_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        "opencode" => agents_table
            .and_then(|t| t.get("opencode_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        "deepseek" => agents_table
            .and_then(|t| t.get("deepseek_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        "agy" => agents_table
            .and_then(|t| t.get("agy_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        "grok" => agents_table
            .and_then(|t| t.get("grok_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        "muse" => agents_table
            .and_then(|t| t.get("muse_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        other => {
            let field = format!("{other}_model");
            crate::owner::text_at(owners, &["agents", &field]).unwrap_or_default()
        }
    }
}

/// Typed agent snapshot row built directly without allocating intermediate `serde_json::Value`
/// `IndexMap` DOM trees for every agent on cold `/agents/snapshot` builds.
pub(crate) fn agent_row_typed(
    member: &Member,
    context: &AgentRowContext<'_>,
    team_ids: Vec<String>,
    live_call_available: bool,
    call_mode: &'static str,
) -> wire::WireAgentRow {
    let AgentRowContext {
        directory,
        families,
        faces,
        owners,
        quota,
        forks,
        at,
    } = *context;
    let record = &member.record;
    let view = member.agent.view();
    let status = &view.status;
    let focused = directory.focus.as_deref() == Some(record.agent_id.as_str());
    let (global, choice) = crate::hidden_coordination::visibility(directory, &record.agent_id);
    let visibility = choice.unwrap_or(global);
    let hides =
        view.can_leave_note && visibility == clarp_kernel::hidden_coordination::Visibility::Hide;
    let newest = if hides {
        view.visible_previews.0.as_ref()
    } else {
        view.newest.as_ref()
    };
    let (last_message, last_message_preview) = wire::preview_and_parts(newest);
    let last_completed_message = if hides {
        view.visible_previews
            .1
            .as_ref()
            .map(wire::preview)
            .unwrap_or_default()
    } else {
        last_message.clone()
    };
    let last_activity = newest.map_or(record.created_at_ms, |row| {
        row.ts_ms.max(record.created_at_ms)
    });
    let live = status.live.as_ref();
    let kind = wire::state_kind(status);
    let (mut latest_state, status_text_ref) = wire::own_state(status);
    let mut status_text = status_text_ref.cloned();
    let (child_count, running_children, processes, working_family) =
        busy_counts(families, member, &view);
    if !processes.is_empty() || !working_family.is_empty() {
        let at_work = ["thinking", "tool", "compacting", "background"];
        if !at_work.contains(&latest_state.as_str()) {
            latest_state = "background".to_owned();
        }
        if status_text.is_none() {
            status_text = Some(helpers::work_summary(working_family, &processes));
        }
    }
    let archived = record.archived_at_ms.is_some();
    let (activity, live_activity, working_audience, working_with) = if archived {
        (None, None, None, None)
    } else {
        let mut activity = wire::activity_typed(record, status, view.stalled_since);
        let mut live_activity = wire::live_activity_typed(
            record,
            status,
            view.backend,
            view.ended.as_ref(),
            view.stalled_since,
        );
        let working = view.working.as_ref();
        let sender = working
            .and_then(wire::WorkingWith::sender)
            .and_then(|(id, _)| {
                directory
                    .named(id)
                    .map(|known| (id, known.record.persona.as_str()))
            });
        if hides
            && working.is_some_and(|with| with.audience() == clarp_kernel::coordination::AGENTS)
        {
            let headline =
                clarp_kernel::hidden_coordination::working_headline(sender.map(|(_, name)| name));
            wire::veil_activity_typed(&mut activity, &headline);
            wire::veil_live_typed(&mut live_activity, &headline);
        }
        (
            Some(activity),
            Some(live_activity),
            working.map(wire::WorkingWith::audience),
            sender.map(|(id, name)| wire::WireWorkingWith {
                agent_id: id.to_owned(),
                name: name.to_owned(),
            }),
        )
    };
    let own = record.avatar.as_deref().map(|digest| {
        let version = clarp_kernel::personas::version(digest);
        clarp_kernel::portraits::address(crate::personas::OF_AGENTS, &record.agent_id, version)
    });
    let model_avatar_url = match &own {
        Some(_) => String::new(),
        None => {
            let default = default_model_for_backend(owners, view.backend);
            faces.on_model(&record.persona, view.backend, &record.model, &default)
        }
    };
    let avatar_url = match own {
        Some(own) => own,
        None if record.avatar_symbol.is_empty() => faces.of(&record.persona, view.backend),
        None => String::new(),
    };
    let bound = record.bound();
    let (codex_home, codex_provider) = if record.codex_bound() {
        (
            Some(record.codex_home.clone()),
            Some(record.codex_provider.clone()),
        )
    } else {
        (None, None)
    };
    let (agy_home, agy_provider) = if record.agy_bound() {
        (
            Some(record.agy_home.clone()),
            Some(record.agy_provider.clone()),
        )
    } else {
        (None, None)
    };
    let cloud_speech = (bound || record.cloud_speech.is_some()).then(|| record.speaks_to_cloud());
    let readers = (bound || !record.readers.is_empty()).then(|| record.readers.clone());
    let helper_chat = record.is_helper_chat().then_some(true);
    let model = if record.model.is_empty() {
        status.answered_by.clone().unwrap_or_default()
    } else {
        record.model.clone()
    };
    let context_window = clarp_backend::context_window_for_model(&record.backend, &model);
    let keep_str = |value: String| (!archived || !value.is_empty()).then_some(value);
    let keep_bool = |value: bool| (!archived || value).then_some(value);
    let keep_usize = |value: usize| (!archived || value != 0).then_some(value);
    let keep_u64 = |value: u64| (!archived || value != 0).then_some(value);
    let keep_i64 = |value: i64| (!archived || value != 0).then_some(value);
    let mcp_servers = {
        let servers = record.mcp_servers.clone().unwrap_or_default();
        (!archived || !servers.is_empty()).then_some(servers)
    };
    let last_message_id = newest
        .map(|row| row.entry.id())
        .unwrap_or_default()
        .to_owned();
    let backend_quota = (!archived)
        .then(|| quota.of(view.backend, &record.model))
        .filter(|value| !value.is_null());
    let account_quota = (!archived).then(|| quota.account_quota(view.backend)).flatten();
    let transit = (!archived)
        .then(|| crate::agent_transit::running_of(&record.agent_id))
        .filter(|value| !value.is_null());
    let last_compaction = if archived {
        status.last_compaction.clone().map(Some)
    } else {
        Some(status.last_compaction.clone())
    };
    let moved = if archived {
        status.moved.clone().map(Some)
    } else {
        Some(status.moved.clone())
    };
    let pending_decision_ids = view.books.artifacts.pending_decision_ids(at.now_ms);
    let pending_decision_count = pending_decision_ids.len();
    let (pending_decision_ids, pending_decision_count) =
        if !archived || pending_decision_count > 0 {
            (Some(pending_decision_ids), Some(pending_decision_count))
        } else {
            (None, None)
        };
    wire::WireAgentRow {
        agent_id: record.agent_id.clone(),
        session: record.session.clone(),
        persona: record.persona.clone(),
        backend: view.backend,
        cwd: record.cwd.clone(),
        model,
        effort: record.effort.clone(),
        voice_id: record.voice_id.clone(),
        avatar_symbol: keep_str(record.avatar_symbol.clone()),
        avatar_url,
        avatar_generation_status: None,
        model_avatar_url: keep_str(model_avatar_url),
        mcp_servers,
        heartbeat_enabled: keep_bool(record.heartbeat_enabled),
        muted: keep_bool(record.muted),
        snoozed_until: record.active_snoozed_until(at.now_ms),
        quiet: keep_bool(record.is_quiet()),
        archived_at: record.archived_at_ms,
        archived_by: record.archived_by.clone(),
        created_at: record.created_at_ms,
        role: record.role().to_owned(),
        is_janitor: record.is_janitor,
        parent_agent_id: record.parent_agent_id.clone(),
        helper_state: families.helper_state(member).map(str::to_owned),
        child_count: keep_usize(child_count),
        running_children: keep_usize(running_children),
        team_ids,
        schedules: (!archived).then_some(&[]),
        goal: view
            .native_goal
            .as_ref()
            .map(clarp_kernel::agent_goal::Goal::public),
        call_mode,
        interaction_capabilities: (!archived).then_some(wire::WireInteractionCapabilities {
            can_chat: !record.is_janitor,
            can_inspect: true,
            can_restart: !record.is_janitor,
            can_voice_target: !record.is_janitor,
        }),
        backend_session_id: keep_str(wire::session_name(record, status)),
        conversation_id: keep_str(wire::conversation_id(record, status)),
        head_revision: keep_u64(status.head_revision),
        last_message_id: keep_str(last_message_id),
        last_message: keep_str(last_message),
        last_message_preview,
        last_completed_message: keep_str(last_completed_message),
        alive: true,
        busy: keep_bool(live.is_some()),
        focused: keep_bool(focused),
        latest_state,
        latest_state_ts: wire::state_stamp(record, status),
        turn_started_at: keep_i64(live.map_or(0, |live| live.started_at_ms)),
        last_activity,
        last_turn_end: keep_i64(status.completed_at_ms.unwrap_or(0)),
        status_text,
        activity,
        live_activity,
        compacting: keep_bool(kind == clarp_protocol::events::AgentStateKind::Compacting),
        context_tokens: status.context_tokens,
        context_window,
        last_compaction,
        queued_turn_count: keep_usize(status.queue_depth),
        queued_turn_revision: keep_u64(status.queue_revision),
        queue_paused: keep_bool(status.paused),
        backend_quota,
        account_quota,
        background_jobs: (!archived).then_some(wire::WireBackgroundJobs {
            count: processes.len(),
            sub_agents: running_children,
        }),
        codex_home,
        codex_provider,
        agy_home,
        agy_provider,
        cloud_speech,
        readers,
        helper_chat,
        stalled_since: view.stalled_since,
        stalled_action: view.stalled_since.map(|_| "stop"),
        moved,
        coordination_visibility: visibility,
        coordination_override: choice,
        conversation_fork: keep_bool(forks.allows(
            &record.backend,
            &record.agent_id,
            &record.session,
        )),
        chat_view: crate::chat_view::preference(directory, &record.agent_id),
        working_audience,
        working_with,
        availability: (!archived).then(|| crate::availability::of_member_typed(member, &view, at)),
        transit,
        live_call_available: keep_bool(live_call_available),
        voice_profile: None,
        pending_decision_ids,
        pending_decision_count,
    }
}

struct TypedAgentRows {
    agents: Vec<wire::WireAgentRow>,
    personas: Vec<Value>,
    voices: clarp_kernel::voice_profile::HostView,
    quota_epoch: Option<u64>,
    limits_after: u64,
}

#[derive(Default)]
struct PrefetchedRows {
    calls_taking: Option<(HashSet<String>, HashSet<String>)>,
    quota: Option<(Arc<crate::quota::Rows>, Option<u64>, u64)>,
}

async fn agent_rows_typed(
    app: &App,
    directory: &Directory,
    limited: bool,
    families: &Families,
    without_archived: bool,
    prefetched: PrefetchedRows,
) -> TypedAgentRows {
    let (quota, quota_epoch, limits_after) = match prefetched.quota {
        Some(prefetched_quota) => prefetched_quota,
        None => {
            let limits_before = app.limits.version();
            let quota = Arc::new(crate::quota::rows(app).await);
            let limits_after = app.limits.version();
            let quota_epoch = app.snapshot_cache.record_quota_rows(
                Arc::clone(&quota),
                limits_before,
                limits_after,
            );
            (quota, quota_epoch, limits_after)
        }
    };
    let at = crate::availability::At::of(app);
    let (live_defaults, live_available) = match prefetched.calls_taking {
        Some(taking) => taking,
        None => app.calls.taking(app).await,
    };
    let owners = app.mouth.owners_from(directory);
    let forks = crate::conversation_forks::Named::read();
    let teams = app
        .teams
        .read(|teams, _| clarp_kernel::teams::memberships(teams));
    let team_ids = |member: &Member| {
        teams
            .get(&member.record.agent_id)
            .cloned()
            .unwrap_or_default()
    };
    let context = AgentRowContext {
        directory,
        families,
        faces: &app.faces,
        owners: &owners,
        quota: &quota,
        forks: &forks,
        at: &at,
    };
    let wanted = |member: &Member| !(without_archived && member.record.archived_at_ms.is_some());
    let mut agents: Vec<wire::WireAgentRow> = directory
        .members
        .iter()
        .filter(|member| wanted(member))
        .map(|member| {
            let live_call_available = live_available.contains(&member.record.session);
            let call_mode = if live_defaults.contains(&member.record.session) {
                clarp_kernel::live_call::LIVE
            } else {
                "classic"
            };
            agent_row_typed(
                member,
                &context,
                team_ids(member),
                live_call_available,
                call_mode,
            )
        })
        .collect();
    if directory.janitors.iter().any(|member| wanted(member)) {
        let jobs = crate::janitors::jobs(app).await;
        for member in directory.janitors.iter().filter(|member| wanted(member)) {
            let mut row = agent_row_typed(member, &context, team_ids(member), false, "classic");
            let job = jobs.get(&member.record.agent_id).map_or("", String::as_str);
            row.avatar_url = app.faces.janitor(clarp_kernel::janitors::portrait(job));
            row.model_avatar_url = row.archived_at.is_none().then(String::new);
            agents.push(row);
        }
    }
    let under_way = crate::pictures::under_way(app).await;
    let [named, cartesia, gemini] = crate::owner::personas(&owners);
    let mut personas = directory.personas.listed(&clarp_kernel::personas::Owner {
        roster: &named,
        cartesia: &cartesia,
        gemini: &gemini,
    });
    if !under_way.is_empty() {
        let mut by_name = HashMap::new();
        for persona in &mut personas {
            let id = persona["id"].as_str().unwrap_or("").to_string();
            if let Some(status) = under_way.get(&id) {
                persona["avatar_generation_status"] = json!(status);
                let name = persona["name"].as_str().unwrap_or("").to_lowercase();
                by_name.insert(name, status.clone());
            }
        }
        for row in &mut agents {
            let bare = row.avatar_symbol.as_deref().unwrap_or("").is_empty()
                && !row.is_janitor
                && directory.by_session(&row.session).is_some_and(|member| {
                    member.record.avatar.is_none() && member.record.avatar_symbol.is_empty()
                });
            if bare && let Some(status) = by_name.get(&row.persona.to_lowercase()) {
                row.avatar_generation_status = Some(status.clone());
            }
        }
    }
    let voices = crate::profile::view(&app.mouth, &app.ears, directory, &owners);
    let mut profiles: HashMap<String, Value> = crate::profile::all_active(&voices, directory)
        .into_iter()
        .collect();
    for row in &mut agents {
        if row.archived_at.is_none()
            && let Some(profile) = profiles.remove(row.session.as_str())
        {
            row.voice_profile = Some(profile);
        }
    }
    if limited {
        for row in &mut agents {
            row.cwd.clear();
        }
    }
    TypedAgentRows {
        agents,
        personas,
        voices,
        quota_epoch,
        limits_after,
    }
}

#[derive(Serialize)]
struct WireSnapshot<'a> {
    agents: &'a [wire::WireAgentRow],
    focus: &'a Option<String>,
    roster: &'a [&'a str],
    voice_defaults: &'a Value,
    voice_profile_version: &'a str,
    personas: &'a [Value],
    available_mcp_servers: &'a [String],
    model_avatars: bool,
    tool_explanations: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    archived_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    archived_parents: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<u64>,
}

/// The fields of an agent's row that the agents it made and the processes it left running
/// decide: `child_count`, `running_children`, `background_jobs`, and `latest_state` and
/// `status_text`, which `row` holds as the agent's own (`wire::own_state`) and which say
/// `background` and that work where the agent itself is idle. The snapshot's row and the
/// maker's fields in an `agent-roster` event (`crate::roster_fields`) are both made here.
pub(crate) fn busy_with(
    row: &mut Value,
    families: &Families,
    member: &Member,
    view: &crate::agent::View,
) {
    // Two things keep an agent busy after its turn: helpers it made that are working, and
    // background processes it left running. A job that only mirrors one of its helpers is
    // not a process of its own.
    let none = Family::default();
    let family = families
        .families
        .get(&member.record.agent_id)
        .unwrap_or(&none);
    let helper_sessions: Vec<&str> = family.helper_sessions.iter().map(String::as_str).collect();
    let processes: Vec<helpers::Process> = view
        .jobs
        .iter()
        .filter(|job| job.status.is_active())
        .filter(|job| {
            !view.mirrored_provider(&job.id)
                && wire::mirrored_helper(job, &helper_sessions).is_none()
        })
        .map(|job| helpers::Process {
            title: job.title.clone(),
            progress: job.progress_text.clone(),
            active_at_ms: job.progress_at_ms.unwrap_or(job.started_at_ms),
        })
        .collect();
    row["child_count"] = json!(family.children);
    row["running_children"] = json!(family.working.len());
    row["background_jobs"] =
        json!({ "count": processes.len(), "sub_agents": family.working.len() });
    if !processes.is_empty() || !family.working.is_empty() {
        // The apps draw it as working, not as idle; and its line says what goes on, when
        // the agent did not say so itself.
        let at_work = ["thinking", "tool", "compacting", "background"];
        if !at_work.contains(&row["latest_state"].as_str().unwrap_or("")) {
            row["latest_state"] = json!("background");
        }
        if row["status_text"].is_null() {
            row["status_text"] = json!(helpers::work_summary(&family.working, &processes));
        }
    }
}

/// What an `agent-roster` event carries for an agent's maker when a helper of it moved: the
/// fields [`busy_with`] decides, as its row in the snapshot has them now. `above` is the walk
/// the event's other fields were made with.
pub(crate) fn family_fields(
    directory: &Directory,
    member: &Member,
    above: &crate::fleet::AboveWork,
) -> Value {
    let view = member.agent.view();
    let (state, said) = wire::own_state(&view.status);
    let mut fields = json!({ "latest_state": state, "status_text": said });
    let families = Families::of_parent_with(directory, &member.record.agent_id, above.clone());
    busy_with(&mut fields, &families, member, &view);
    fields
}

#[derive(Debug, Deserialize)]
struct SnapshotQuery {
    include_archived: Option<String>,
    after_revision: Option<u64>,
}

/// The rows of agents, made as the snapshot makes them, and what its head is made from.
struct AgentRows {
    agents: Vec<Value>,
    /// The personas, with the making of their pictures under way.
    personas: Vec<Value>,
    voices: clarp_kernel::voice_profile::HostView,
    quota_epoch: Option<u64>,
    limits_after: u64,
}

/// The rows of the agents and janitors `wanted` keeps, in the snapshot's order, each as
/// `GET /agents/snapshot` has it: [`snapshot`] and the read of one row ([`one_agent`]) both
/// make them here, so the two cannot differ. `families` counts at least the families of the
/// agents wanted.
async fn agent_rows(
    app: &App,
    directory: &Directory,
    principal: &Principal,
    families: &Families,
    wanted: &(dyn Fn(&Member) -> bool + Sync),
    single: Option<&Member>,
) -> AgentRows {
    let limits_before = app.limits.version();
    let quota = Arc::new(crate::quota::rows(app).await);
    let limits_after = app.limits.version();
    let quota_epoch =
        app.snapshot_cache
            .record_quota_rows(Arc::clone(&quota), limits_before, limits_after);
    let at = crate::availability::At::of(app);
    // Which agents the user calls live: by their profiles, as they are now.
    let (live_defaults, live_available) = app.calls.taking(app).await;
    let owners = app.mouth.owners_from(directory);
    let forks = crate::conversation_forks::Named::read();
    let teams = app
        .teams
        .read(|teams, _| clarp_kernel::teams::memberships(teams));
    let team_ids = |member: &Member| {
        teams
            .get(&member.record.agent_id)
            .map_or(&[][..], Vec::as_slice)
    };
    let context = AgentRowContext {
        directory,
        families,
        faces: &app.faces,
        owners: &owners,
        quota: &quota,
        forks: &forks,
        at: &at,
    };
    let mut agents: Vec<Value> = if let Some(target) = single {
        if target.record.is_janitor {
            let jobs = crate::janitors::jobs(app).await;
            let mut row = agent_row(target, &context);
            row["team_ids"] = json!(team_ids(target));
            row["live_call_available"] = json!(false);
            let job = jobs.get(&target.record.agent_id).map_or("", String::as_str);
            row["avatar_url"] = json!(app.faces.janitor(clarp_kernel::janitors::portrait(job)));
            row["model_avatar_url"] = json!("");
            vec![row]
        } else {
            let mut row = agent_row(target, &context);
            row["team_ids"] = json!(team_ids(target));
            row["live_call_available"] = json!(live_available.contains(&target.record.session));
            if live_defaults.contains(&target.record.session) {
                row["call_mode"] = json!(clarp_kernel::live_call::LIVE);
            }
            vec![row]
        }
    } else {
        let mut list: Vec<Value> = directory
            .members
            .iter()
            .filter(|member| wanted(member))
            .map(|member| {
                let mut row = agent_row(member, &context);
                row["team_ids"] = json!(team_ids(member));
                row["live_call_available"] = json!(live_available.contains(&member.record.session));
                if live_defaults.contains(&member.record.session) {
                    row["call_mode"] = json!(clarp_kernel::live_call::LIVE);
                }
                row
            })
            .collect();
        // And the janitors, after them: members of the fleet that are no agents to chat with.
        // An app tells them by `is_janitor` and lists them apart; each is shown with the
        // picture of its job.
        if directory.janitors.iter().any(|member| wanted(member)) {
            let jobs = crate::janitors::jobs(app).await;
            for member in directory.janitors.iter().filter(|member| wanted(member)) {
                let mut row = agent_row(member, &context);
                row["team_ids"] = json!(team_ids(member));
                row["live_call_available"] = json!(false);
                let job = jobs.get(&member.record.agent_id).map_or("", String::as_str);
                row["avatar_url"] = json!(app.faces.janitor(clarp_kernel::janitors::portrait(job)));
                row["model_avatar_url"] = json!("");
                list.push(row);
            }
        }
        list
    };
    // A contact's picture under way, said on the contact and on its agents that have neither a
    // picture nor a symbol of their own (`avatar_generation_status_for_agent`).
    let under_way = crate::pictures::under_way(app).await;
    // Who an agent can be: the personas this Host has built in, with the voices the owner's
    // file gives them and the look the owner gave them, and the personas the owner made.
    // Single-agent reads do not return `personas`, so skip listing them unless a portrait is under way.
    let mut personas = if single.is_none() || !under_way.is_empty() {
        let [named, cartesia, gemini] = crate::owner::personas(&owners);
        directory.personas.listed(&clarp_kernel::personas::Owner {
            roster: &named,
            cartesia: &cartesia,
            gemini: &gemini,
        })
    } else {
        Vec::new()
    };
    if !under_way.is_empty() {
        let mut by_name = HashMap::new();
        for persona in &mut personas {
            let id = persona["id"].as_str().unwrap_or("").to_string();
            if let Some(status) = under_way.get(&id) {
                persona["avatar_generation_status"] = json!(status);
                let name = persona["name"].as_str().unwrap_or("").to_lowercase();
                by_name.insert(name, status.clone());
            }
        }
        for row in &mut agents {
            let session = row["session"].as_str().unwrap_or("");
            let bare = row["avatar_symbol"].as_str().unwrap_or("").is_empty()
                && row["is_janitor"] != true
                && directory.by_session(session).is_some_and(|member| {
                    member.record.avatar.is_none() && member.record.avatar_symbol.is_empty()
                });
            let name = row["persona"].as_str().unwrap_or("").to_lowercase();
            if let Some(status) = by_name.get(&name).filter(|_| bare) {
                row["avatar_generation_status"] = json!(status);
            }
        }
    }
    // How each agent sounds and is heard, from one view of the Host and one pass over its
    // active agents; an archived agent speaks to nobody and has none.
    let voices = crate::profile::view(&app.mouth, &app.ears, directory, &owners);
    if let Some(target) = single {
        if target.record.archived_at_ms.is_none()
            && let Some(row) = agents.first_mut()
        {
            row["voice_profile"] = crate::profile::one_member(&voices, directory, target);
        }
    } else {
        let mut profiles: HashMap<String, Value> = crate::profile::all_active(&voices, directory)
            .into_iter()
            .collect();
        for row in &mut agents {
            let session = row["session"].as_str().unwrap_or("");
            if let Some(profile) = profiles.remove(session) {
                row["voice_profile"] = profile;
            }
        }
    }
    if matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    ) {
        clarp_kernel::devices::limit_snapshot_cwd(&mut agents);
    }
    AgentRows {
        agents,
        personas,
        voices,
        quota_epoch,
        limits_after,
    }
}

/// `GET /agents/{session}`: one agent's row (or a janitor's), exactly as `GET
/// /agents/snapshot` has it now, put away or not (feature `agent_row`, issue 809). An app
/// reads it for an `agent-roster` event about one agent that does not carry its change,
/// in place of the whole snapshot. A reader who may not read the agent is given the row as
/// the snapshot gives it that reader (`crate::bound_privacy`); a session the Host does not
/// have is 404.
async fn one_agent(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Path(session): Path<String>,
    headers: HeaderMap,
) -> Response {
    let directory = app.fleet.directory();
    let session = session.trim();
    let Some(member) = directory.by_session_any(session) else {
        let why = format!("No agent session: {session}");
        let told = json!({ "error": "agent_not_found", "message": why });
        return (StatusCode::NOT_FOUND, Json(told)).into_response();
    };
    let agent_id = member.record.agent_id.clone();
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    if is_owner_reader(&principal, &headers) {
        let now_ms = app.clock.now_ms();
        let view = member.agent.view();
        let alive_ms = relevant_alive_ms(member, &view, now_ms);
        let mut cache_probe = if !crate::agent_transit::has_running()
            && let Some(owners_stamp) =
                crate::owner::FileStamp::snapshot_stamp(app.config.speech_keys.as_deref())
            && let Some(forks_stamp) = crate::owner::FileStamp::snapshot_stamp(
                crate::config::host_config_file().as_deref(),
            )
            && let Some(quota_auth_stamps) = quota_auth_stamps()
            && let Some(faces_stamps) = faces_dir_stamps(&app)
        {
            let directory_epoch = app.fleet.directory_epoch();
            let computer_jobs_epoch = if app.config.contact_pictures {
                app.fleet.computer_jobs_epoch()
            } else {
                0
            };
            let janitors_kept_epoch = if member.record.is_janitor {
                app.fleet.janitors_kept_epoch()
            } else {
                0
            };
            let kept_epoch = app.fleet.kept_epoch();
            let mutation_epoch = app.snapshot_cache.mutation_epoch.load(Ordering::Acquire);
            let (calls_hash, calls_taking) = if !member.record.is_janitor {
                probe_calls_taking(&app, kept_epoch, mutation_epoch).await
            } else {
                (0, None)
            };
            let quota_epoch_opt = app.snapshot_cache.quota_epoch(app.limits.version());
            let availability_quota = Arc::clone(&app.hub.availability_quota.borrow());
            let voice_names_sig = app.mouth.cached_voice_names_sig();
            let cartesia_voices = app.mouth.cartesia_voices_ref();
            let ears_profile = app.ears.as_profiled(&directory);
            let key = OneAgentCacheKey {
                agent_id: agent_id.clone(),
                limited,
                directory_epoch,
                computer_jobs_epoch,
                janitors_kept_epoch,
                alive_ms,
                quota_epoch: quota_epoch_opt.unwrap_or(0),
                seats_told: app.seats.told(),
                teams_version: app.teams.version(),
                calls_hash,
                owners_stamp,
                forks_stamp,
                quota_auth_stamps,
                faces_stamps,
                voice_names_sig,
                ears_profile,
            };
            Some((
                key,
                quota_epoch_opt.is_some(),
                availability_quota,
                cartesia_voices,
                calls_taking,
            ))
        } else {
            None
        };
        if let Some((key, true, availability_quota, cartesia_voices, _)) = &cache_probe {
            let hit = {
                let entries = app
                    .snapshot_cache
                    .one_agent
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                entries
                    .iter()
                    .find(|entry| {
                        entry.key == *key
                            && weak_arc_eq(&entry.directory, &directory)
                            && weak_arc_eq(&entry.availability_quota, availability_quota)
                            && opt_weak_arc_eq(
                                entry.cartesia_voices.as_ref(),
                                cartesia_voices.as_ref(),
                            )
                            && weak_arc_eq(&entry.view, &view)
                            && descendants_match(&entry.descendants, &directory)
                            && now_ms >= entry.cached_at_ms
                            && now_ms - entry.cached_at_ms < entry.ttl_ms
                    })
                    .map(|entry| (entry.etag.clone(), entry.exact_digest, entry.body.clone()))
            };
            if let Some((etag, exact_digest, body)) = hit {
                if if_none_match_hits(&headers, &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
        }
        let descendants = cache_probe
            .is_some()
            .then(|| collect_descendants(&directory, &agent_id));
        let families = Families::of_parent(&directory, &agent_id);
        let limits_before = app.limits.version();
        let quota = Arc::new(crate::quota::rows(&app).await);
        let limits_after = app.limits.version();
        let recorded_quota_epoch =
            app.snapshot_cache
                .record_quota_rows(Arc::clone(&quota), limits_before, limits_after);
        let at = crate::availability::At::of(&app);
        let calls_taking = match &mut cache_probe {
            Some((_, _, _, _, calls)) => calls.take(),
            None => None,
        };
        let (live_defaults, live_available) = if member.record.is_janitor {
            (HashSet::new(), HashSet::new())
        } else if let Some(taking) = calls_taking {
            taking
        } else {
            app.calls.taking(&app).await
        };
        let owners = app.mouth.owners_from(&directory);
        let forks = crate::conversation_forks::Named::read();
        let team_ids = app.teams.read(|teams, _| {
            clarp_kernel::teams::memberships(teams)
                .remove(&agent_id)
                .unwrap_or_default()
        });
        let context = AgentRowContext {
            directory: &directory,
            families: &families,
            faces: &app.faces,
            owners: &owners,
            quota: &quota,
            forks: &forks,
            at: &at,
        };
        let mut row = if member.record.is_janitor {
            let jobs = crate::janitors::jobs(&app).await;
            let mut row = agent_row_typed(member, &context, team_ids, false, "classic");
            let job = jobs.get(&agent_id).map_or("", String::as_str);
            row.avatar_url = app.faces.janitor(clarp_kernel::janitors::portrait(job));
            row.model_avatar_url = row.archived_at.is_none().then(String::new);
            row
        } else {
            let live_call_available = live_available.contains(&member.record.session);
            let call_mode = if live_defaults.contains(&member.record.session) {
                clarp_kernel::live_call::LIVE
            } else {
                "classic"
            };
            agent_row_typed(member, &context, team_ids, live_call_available, call_mode)
        };
        let under_way = crate::pictures::under_way(&app).await;
        if !under_way.is_empty()
            && row.avatar_symbol.as_deref().unwrap_or("").is_empty()
            && !row.is_janitor
            && member.record.avatar.is_none()
        {
            let [named, cartesia, gemini] = crate::owner::personas(&owners);
            let personas = directory.personas.listed(&clarp_kernel::personas::Owner {
                roster: &named,
                cartesia: &cartesia,
                gemini: &gemini,
            });
            let wanted_name = row.persona.to_lowercase();
            for persona in &personas {
                let id = persona["id"].as_str().unwrap_or("");
                if let Some(status) = under_way.get(id)
                    && persona["name"].as_str().unwrap_or("").to_lowercase() == wanted_name
                {
                    row.avatar_generation_status = Some(status.clone());
                    break;
                }
            }
        }
        if member.record.archived_at_ms.is_none() {
            let voices = crate::profile::view(&app.mouth, &app.ears, &directory, &owners);
            row.voice_profile = Some(crate::profile::one_member(&voices, &directory, member));
        }
        if limited {
            row.cwd.clear();
        }
        let ttl_ms = row
            .availability
            .as_ref()
            .and_then(|availability| {
                row_next_transition_ms(
                    availability,
                    row.busy.unwrap_or(false),
                    member.agent.last_alive_ms(),
                    now_ms,
                )
            })
            .map_or(SNAPSHOT_TTL_QUIET_MS, |at| {
                at.saturating_sub(now_ms).clamp(1, SNAPSHOT_TTL_QUIET_MS)
            });
        if let Ok(mut serialized) = serde_json::to_vec(&row) {
            if serialized.capacity() > serialized.len() + serialized.len() / 8 {
                serialized.shrink_to_fit();
            }
            let caller = crate::tagged::Caller {
                reader: crate::bound_privacy::Reader::Owner,
                limited,
            };
            let raw = crate::tagged::tag_raw(&caller, &serialized);
            let etag = crate::tagged::hex16(&raw);
            let exact_digest = crate::tagged::ExactDigest(raw);
            let bytes = axum::body::Bytes::from(serialized);
            if ttl_ms > 0
                && let (
                    Some((mut key, _, availability_quota, cartesia_voices, _)),
                    Some(descendants),
                    Some(quota_epoch),
                ) = (cache_probe, descendants, recorded_quota_epoch)
                && app.limits.version() == limits_after
                && app.fleet.directory_epoch() == key.directory_epoch
                && (!app.config.contact_pictures
                    || app.fleet.computer_jobs_epoch() == key.computer_jobs_epoch)
                && (!member.record.is_janitor
                    || app.fleet.janitors_kept_epoch() == key.janitors_kept_epoch)
            {
                key.quota_epoch = quota_epoch;
                let mut entries = app
                    .snapshot_cache
                    .one_agent
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                entries.retain(|entry| {
                    !(entry.key.agent_id == key.agent_id && entry.key.limited == key.limited)
                });
                if entries.len() >= ONE_AGENT_CACHE_MAX {
                    entries.remove(0);
                }
                entries.push(CachedOneAgent {
                    key,
                    directory: Arc::downgrade(&directory),
                    availability_quota: Arc::downgrade(&availability_quota),
                    cartesia_voices: cartesia_voices.as_ref().map(Arc::downgrade),
                    view: Arc::downgrade(&view),
                    descendants,
                    etag: etag.clone(),
                    exact_digest,
                    body: bytes.clone(),
                    cached_at_ms: now_ms,
                    ttl_ms,
                });
            }
            if if_none_match_hits(&headers, &etag) {
                return crate::tagged::not_modified(&etag);
            }
            return cached_snapshot_response(&etag, exact_digest, bytes);
        }
    }
    let families = Families::of_parent(&directory, &agent_id);
    let wanted = |member: &Member| member.record.agent_id == agent_id;
    let rows = agent_rows(
        &app,
        &directory,
        &principal,
        &families,
        &wanted,
        Some(member.as_ref()),
    )
    .await;
    let row = rows.agents.into_iter().next().unwrap_or(Value::Null);
    Json(row).into_response()
}

/// Every agent of the Host. With `include_archived=0` the ones that are put away are left
/// out and counted: `GET /agents/archived` pages them.
async fn snapshot(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<SnapshotQuery>,
    headers: HeaderMap,
) -> Response {
    let directory = app.fleet.directory();
    let without_archived = query
        .include_archived
        .as_deref()
        .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"));
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let owner_reader = is_owner_reader(&principal, &headers);
    let put_away = |member: &Arc<Member>| member.record.archived_at_ms.is_some();
    if let Some(after_rev) = query.after_revision {
        let families = Families::of(&directory);
        let TypedAgentRows {
            agents,
            personas,
            voices,
            ..
        } = agent_rows_typed(
            &app,
            &directory,
            limited,
            &families,
            without_archived,
            PrefetchedRows::default(),
        )
        .await;
        let delta_key = format!("snap:{limited}:{without_archived}");
        let digests: Vec<(String, [u8; 32])> = agents
            .iter()
            .map(|row| {
                let bytes = serde_json::to_vec(row).unwrap_or_default();
                (row.agent_id.clone(), crate::delta::digest_bytes(&bytes))
            })
            .collect();
        let digest_refs: Vec<(&str, [u8; 32])> = digests
            .iter()
            .map(|(id, d)| (id.as_str(), *d))
            .collect();
        let outcome = app
            .snapshot_cache
            .snapshot_delta
            .diff(&delta_key, &digest_refs, after_rev);
        let (voice_defaults, voice_profile_version) = crate::profile::head(&voices);
        let available_mcp_servers = resolve_mcp_servers(&app).await;
        let model_avatars = clarp_kernel::portraits::model_avatars(
            directory.setting(clarp_kernel::portraits::MODEL_SETTING),
        );
        let tool_explanations = apps::explanations_told(&app);
        let (archived_count, archived_parents) = if without_archived {
            let all = directory.members.iter().chain(&directory.janitors);
            let count = all.filter(|member| put_away(member)).count();
            (Some(count), Some(Families::archived_parents(&directory)))
        } else {
            (None, None)
        };
        let mut body = match outcome {
            crate::delta::DeltaOutcome::Delta {
                revision,
                changed,
                removed,
            } => {
                let changed_rows: Vec<&wire::WireAgentRow> =
                    changed.into_iter().map(|i| &agents[i]).collect();
                json!({
                    "agents": changed_rows,
                    "removed": removed,
                    "revision": revision,
                    "delta": true,
                    "full": false,
                    "focus": directory.focus,
                    "voice_defaults": voice_defaults,
                    "voice_profile_version": voice_profile_version,
                    "personas": personas,
                    "available_mcp_servers": available_mcp_servers.as_slice(),
                    "model_avatars": model_avatars,
                    "tool_explanations": tool_explanations,
                })
            }
            crate::delta::DeltaOutcome::Full { revision } => {
                json!({
                    "agents": agents,
                    "removed": [],
                    "revision": revision,
                    "delta": false,
                    "full": true,
                    "focus": directory.focus,
                    "voice_defaults": voice_defaults,
                    "voice_profile_version": voice_profile_version,
                    "personas": personas,
                    "available_mcp_servers": available_mcp_servers.as_slice(),
                    "model_avatars": model_avatars,
                    "tool_explanations": tool_explanations,
                })
            }
        };
        if let Some(count) = archived_count {
            body["archived_count"] = json!(count);
        }
        if let Some(parents) = archived_parents {
            body["archived_parents"] = json!(parents);
        }
        return Json(body).into_response();
    }
    if owner_reader {
        let now_ms = app.clock.now_ms();
        let fast_probe = snapshot_cache_key(&app, &directory, without_archived, limited).await;
        if let Some(probe) = &fast_probe
            && probe.quota_ready
            && let Some((etag, exact_digest, body)) =
                lookup_owner_snapshot(&app, probe, &directory, now_ms)
        {
            if if_none_match_hits(&headers, &etag) {
                return crate::tagged::not_modified(&etag);
            }
            return cached_snapshot_response(&etag, exact_digest, body);
        }
        // Singleflight coalescing on cache miss or stale `limits.version()`: simultaneous client
        // reconnects share one build + serialization, and read-only quota probes re-check the
        // cache before constructing any agent rows.
        let _fill = app.snapshot_cache.snapshot_fill.lock().await;
        let directory = app.fleet.directory();
        let now_ms = app.clock.now_ms();
        let mut cache_probe = snapshot_cache_key(&app, &directory, without_archived, limited).await;
        let mut prefetched = PrefetchedRows::default();
        if let Some(probe) = &mut cache_probe {
            if !probe.quota_ready {
                let limits_before = app.limits.version();
                let quota = Arc::new(crate::quota::rows(&app).await);
                let limits_after = app.limits.version();
                let quota_epoch = app.snapshot_cache.record_quota_rows(
                    Arc::clone(&quota),
                    limits_before,
                    limits_after,
                );
                if let Some(ep) = quota_epoch {
                    probe.key.quota_epoch = ep;
                    probe.quota_ready = true;
                }
                prefetched.quota = Some((quota, quota_epoch, limits_after));
            }
            if probe.quota_ready
                && let Some((etag, exact_digest, body)) =
                    lookup_owner_snapshot(&app, probe, &directory, now_ms)
            {
                if if_none_match_hits(&headers, &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            prefetched.calls_taking = probe.calls_taking.take();
        }
        let miss_views_and_alive = cache_probe
            .is_some()
            .then(|| collect_views_and_alive(&directory, now_ms));
        let families = Families::of(&directory);
        let TypedAgentRows {
            agents,
            personas,
            voices,
            quota_epoch,
            limits_after,
        } = agent_rows_typed(
            &app,
            &directory,
            limited,
            &families,
            without_archived,
            prefetched,
        )
        .await;
        let ttl_ms = snapshot_ttl_ms(&agents, &directory, now_ms);
        let mut roster: Vec<String> = Vec::new();
        let mut offered: HashSet<String> = HashSet::new();
        let of_personas = personas
            .iter()
            .filter_map(|persona| persona["name"].as_str());
        let of_agents = directory
            .members
            .iter()
            .map(|member| member.record.persona.as_str());
        for name in of_personas.chain(of_agents) {
            let name = name.trim();
            if !name.is_empty() && offered.insert(name.to_lowercase()) {
                roster.push(name.to_owned());
            }
        }
        drop(offered);
        let (voice_defaults, voice_profile_version) = crate::profile::head(&voices);
        drop(voices);
        let available_mcp_servers = match &cache_probe {
            Some(probe) => Arc::clone(&probe.key.mcp_servers),
            None => resolve_mcp_servers(&app).await,
        };
        let (archived_count, archived_parents) = if without_archived {
            let all = directory.members.iter().chain(&directory.janitors);
            let count = all.filter(|member| put_away(member)).count();
            (Some(count), Some(Families::archived_parents(&directory)))
        } else {
            (None, None)
        };
        let focus = directory.focus.clone();
        let model_avatars = clarp_kernel::portraits::model_avatars(
            directory.setting(clarp_kernel::portraits::MODEL_SETTING),
        );
        let tool_explanations = apps::explanations_told(&app);
        let delta_key = format!("snap:{limited}:{without_archived}");
        let digests: Vec<(String, [u8; 32])> = agents
            .iter()
            .map(|row| {
                let bytes = serde_json::to_vec(row).unwrap_or_default();
                (row.agent_id.clone(), crate::delta::digest_bytes(&bytes))
            })
            .collect();
        let digest_refs: Vec<(&str, [u8; 32])> = digests
            .iter()
            .map(|(id, d)| (id.as_str(), *d))
            .collect();
        let revision = Some(
            app.snapshot_cache
                .snapshot_delta
                .observe(&delta_key, &digest_refs),
        );
        let should_tag = cache_probe.is_some() && miss_views_and_alive.is_some();
        let built = crate::packed::run_heavy(move || {
            let roster_refs: Vec<&str> = roster.iter().map(String::as_str).collect();
            let wire_snapshot = WireSnapshot {
                agents: &agents,
                focus: &focus,
                roster: &roster_refs,
                voice_defaults: &voice_defaults,
                voice_profile_version: &voice_profile_version,
                personas: &personas,
                available_mcp_servers: available_mcp_servers.as_slice(),
                model_avatars,
                tool_explanations,
                archived_count,
                archived_parents,
                revision,
            };
            let mut serialized =
                Vec::with_capacity(agents.len().saturating_mul(1950).max(16 * 1024));
            let ok = serde_json::to_writer(&mut serialized, &wire_snapshot).is_ok();
            drop(wire_snapshot);
            drop(roster_refs);
            drop(roster);
            drop(agents);
            drop(personas);
            drop(available_mcp_servers);
            if !ok {
                return None;
            }
            if serialized.capacity() > serialized.len() + serialized.len() / 8 {
                serialized.shrink_to_fit();
            }
            let digested = should_tag.then(|| {
                let caller = crate::tagged::Caller {
                    reader: crate::bound_privacy::Reader::Owner,
                    limited,
                };
                let raw = crate::tagged::tag_raw(&caller, &serialized);
                (crate::tagged::hex16(&raw), crate::tagged::ExactDigest(raw))
            });
            Some((axum::body::Bytes::from(serialized), digested))
        })
        .await
        .flatten();
        if let Some((bytes, digested)) = built {
            if let (Some(mut probe), Some((views, alive_hash)), Some((etag, exact_digest))) =
                (cache_probe, miss_views_and_alive, digested)
            {
                if ttl_ms > 0
                    && let Some(quota_epoch) = quota_epoch
                    && app.limits.version() == limits_after
                    && app.fleet.directory_epoch() == probe.key.directory_epoch
                    && (!app.config.contact_pictures
                        || app.fleet.computer_jobs_epoch() == probe.key.computer_jobs_epoch)
                    && (directory.janitors.is_empty()
                        || app.fleet.janitors_kept_epoch() == probe.key.janitors_kept_epoch)
                {
                    probe.key.quota_epoch = quota_epoch;
                    let mut entries = app
                        .snapshot_cache
                        .snapshots
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    entries.retain(|entry| {
                        !(entry.key.without_archived == probe.key.without_archived
                            && entry.key.limited == probe.key.limited)
                    });
                    let mut total_bytes: usize = entries.iter().map(|entry| entry.body.len()).sum();
                    while entries.len() >= SNAPSHOT_CACHE_MAX
                        || total_bytes.saturating_add(bytes.len()) > SNAPSHOT_CACHE_TOTAL_MAX_BYTES
                    {
                        if entries.is_empty() {
                            break;
                        }
                        let evicted = entries.remove(0);
                        total_bytes = total_bytes.saturating_sub(evicted.body.len());
                    }
                    entries.push(CachedSnapshot {
                        key: probe.key,
                        directory: Arc::downgrade(&directory),
                        availability_quota: Arc::downgrade(&probe.availability_quota),
                        cartesia_voices: probe.cartesia_voices.as_ref().map(Arc::downgrade),
                        views,
                        alive_hash,
                        etag: etag.clone(),
                        exact_digest,
                        body: bytes.clone(),
                        cached_at_ms: now_ms,
                        ttl_ms,
                    });
                }
                if if_none_match_hits(&headers, &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, bytes);
            }
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
    }
    let now_ms = app.clock.now_ms();
    let families = Families::of(&directory);
    let wanted = |member: &Member| !(without_archived && member.record.archived_at_ms.is_some());
    let AgentRows {
        agents,
        personas,
        voices,
        quota_epoch,
        limits_after,
    } = agent_rows(&app, &directory, &principal, &families, &wanted, None).await;
    let ttl_ms = snapshot_value_ttl_ms(&agents, &directory, now_ms);
    // The names an app offers: every persona's, then every agent's that is none of them,
    // whichever agents were asked for. A name is one name whatever the case of its letters.
    let mut roster: Vec<&str> = Vec::new();
    let mut offered: HashSet<String> = HashSet::new();
    let of_personas = personas
        .iter()
        .filter_map(|persona| persona["name"].as_str());
    let of_agents = directory
        .members
        .iter()
        .map(|member| member.record.persona.as_str());
    for name in of_personas.chain(of_agents) {
        let name = name.trim();
        if !name.is_empty() && offered.insert(name.to_lowercase()) {
            roster.push(name);
        }
    }
    let (voice_defaults, voice_profile_version) = crate::profile::head(&voices);
    let available_mcp_servers = resolve_mcp_servers(&app).await;
    let mut body = json!({
        "agents": agents,
        "focus": directory.focus,
        "roster": roster,
        "voice_defaults": voice_defaults,
        "voice_profile_version": voice_profile_version,
        "personas": personas,
        "available_mcp_servers": available_mcp_servers.as_slice(),
        "model_avatars": clarp_kernel::portraits::model_avatars(directory.setting(clarp_kernel::portraits::MODEL_SETTING)),
        // Nothing explains a tool's use here, and an app is told so wherever it asks: it
        // then shows the tool's own command on the row.
        "tool_explanations": apps::explanations_told(&app),
    });
    if without_archived {
        let all = directory.members.iter().chain(&directory.janitors);
        let archived = all.filter(|member| put_away(member));
        body["archived_count"] = json!(archived.count());
        body["archived_parents"] = json!(Families::archived_parents(&directory));
    }
    let mut response = Json(body).into_response();
    response.extensions_mut().insert(SnapshotCacheHint {
        ttl_ms,
        directory,
        cached_at_ms: now_ms,
        quota_epoch,
        limits_after,
    });
    response
}

/// What the answer to making an agent says of it: the fields of its row that the Python
/// Host answers with.
const MADE_FIELDS: [&str; 20] = [
    "agent_id",
    "session",
    "persona",
    "backend",
    "cwd",
    "model",
    "effort",
    "voice_id",
    "avatar_symbol",
    "muted",
    "heartbeat_enabled",
    "parent_agent_id",
    "role",
    "helper_state",
    "alive",
    "latest_state",
    "last_activity",
    "mcp_servers",
    "avatar_url",
    "avatar_generation_status",
];

/// Why an agent was not made, or not started again, as an app is told.
fn not_made(why: NotMade) -> (StatusCode, Value) {
    match why {
        NotMade::Refused(why) => (StatusCode::BAD_REQUEST, json!({ "error": why })),
        NotMade::Occupied { owner, session } => {
            (StatusCode::CONFLICT, roster::occupied(&owner, &session))
        }
        NotMade::Told(told) => {
            let status = StatusCode::from_u16(told.status).unwrap_or(StatusCode::BAD_REQUEST);
            (
                status,
                json!({ "error": told.code, "message": told.message }),
            )
        }
    }
}

/// How long an agent's turn is given to end when its agent is started again, and how often
/// that is looked at.
const ENDS_WITHIN: Duration = Duration::from_secs(8);
const LOOKED_EVERY: Duration = Duration::from_millis(100);

/// Starts an agent again in place (`POST /agents` with `replace_sid`): the same agent under
/// the same session name, as the request says it is to be, with a new conversation with its
/// tool and an empty one for those who read it. What the request asks for is checked before
/// anything of the agent is touched. A turn that runs is stopped first: the Python Host
/// lets it run on, and its answer is then in no conversation anybody reads.
async fn started_again(
    app: &App,
    replaces: String,
    request: CreateAgentRequest,
    owner: bool,
) -> Result<Result<AgentRecord, NotMade>, (StatusCode, Value)> {
    // A bound agent's binding is its owner's: anyone else starting it again keeps it.
    if !owner && let Some(member) = app.fleet.directory().by_session(&replaces) {
        let before = &member.record;
        let said = |asked: &Option<String>, had: &String| {
            asked
                .as_deref()
                .map_or_else(|| had.clone(), |said| said.trim().to_string())
        };
        let to = crate::bound_privacy::Binding {
            codex_home: said(&request.codex_home, &before.codex_home),
            codex_provider: said(&request.codex_provider, &before.codex_provider),
            agy_home: said(&request.agy_home, &before.agy_home),
            agy_provider: said(&request.agy_provider, &before.agy_provider),
            cloud_speech: request.cloud_speech.or(before.cloud_speech),
        };
        if crate::bound_privacy::must_ask(&crate::bound_privacy::Reader::Unknown, before, &to) {
            let why = "An agent bound to a model provider of its own keeps its binding when \
                anyone but its owner starts it again. Ask him with clarp-admin agent provider.";
            return Err((
                StatusCode::CONFLICT,
                json!({ "error": "own_provider", "message": why }),
            ));
        }
    }
    let unavailable = |why: Unavailable| {
        let why = ApiError::from(why);
        let body = match why.body {
            ErrorBody::Custom(body) => *body,
            _ => json!({ "error": why.error }),
        };
        (why.status, body)
    };
    let checked = app
        .fleet
        .start_again(replaces.clone(), request.clone(), true);
    if let Err(refused) = checked.await.map_err(unavailable)? {
        return Ok(Err(refused));
    }
    let Some(member) = app.fleet.directory().by_session(&replaces).cloned() else {
        let why = "no such agent to replace";
        return Ok(Err(crate::fleet::Told::new(404, why, why).into()));
    };
    // Its log is told first: from there on its conversation is a new one. While a turn of
    // it runs it cannot be: the turn is stopped, its mailbox held meanwhile, and let go
    // again when the agent is started.
    let was_held = member.agent.view().status.paused;
    let mut held = false;
    let mut started = member.agent.start_again().await.map_err(unavailable)?;
    let give_up = tokio::time::Instant::now() + ENDS_WITHIN;
    while !started && tokio::time::Instant::now() < give_up {
        if !held {
            member
                .agent
                .hold(Control::for_relaunch())
                .await
                .map_err(unavailable)?;
            held = true;
        }
        tokio::time::sleep(LOOKED_EVERY).await;
        started = member.agent.start_again().await.map_err(unavailable)?;
    }
    let let_go = || async {
        if held && !was_held {
            let _ = member.agent.resume("relaunch".to_string()).await;
        }
    };
    if !started {
        let_go().await;
        let why = "The agent's turn did not end: the agent was not started again.";
        return Err((
            StatusCode::CONFLICT,
            json!({ "error": "agent_busy", "message": why }),
        ));
    }
    let done = app.fleet.start_again(replaces, request, false);
    let done = done.await.map_err(unavailable);
    let_go().await;
    done
}

fn creation_backend(backend: &str) -> String {
    let backend = clarp_kernel::python::strip(backend).to_ascii_lowercase();
    match backend.as_str() {
        "open-code" | "opencode-ai" => "opencode".to_string(),
        "deep-seek" => "deepseek".to_string(),
        "muse-code" | "musecode" => "muse".to_string(),
        _ => clarp_backend::canonical_id(&backend).to_string(),
    }
}

/// Makes an agent from what a request said: `POST /agents`, and `clarp-admin agent create`.
/// Answers what the Python Host answers: the new agent's session, its name and its row, or
/// why it was not made. With `replace_sid` the agent of that session is started again in
/// place.
pub(crate) async fn make_agent(
    app: &App,
    asked: &serde_json::Map<String, Value>,
) -> Result<Value, (StatusCode, Value)> {
    make_agent_as(app, asked, false).await
}

/// [`make_agent`], where `owner` says the owner asks: only he starts an agent bound to a
/// provider of its own again with another binding (`bound_privacy`).
pub(crate) async fn make_agent_as(
    app: &App,
    asked: &serde_json::Map<String, Value>,
    owner: bool,
) -> Result<Value, (StatusCode, Value)> {
    let refused = |status: StatusCode, code: &str, message: &str| {
        (status, json!({ "error": code, "message": message }))
    };
    let bad = |why: &str| refused(StatusCode::BAD_REQUEST, why, why);
    // A field that is a text, or says nothing.
    let text = |key: &str, what: &str| match asked.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(String::new())),
        Some(Value::String(said)) => Ok(Some(said.clone())),
        Some(_) => Err(bad(&format!("{what} must be a string or null"))),
    };
    let plain = |key: &str| asked.get(key).and_then(Value::as_str).map(str::to_string);
    let presentation = |key: &str| {
        asked.get(key).map(|value| {
            if !clarp_kernel::python::truthy(value) {
                String::new()
            } else if let Some(value) = value.as_str() {
                value.to_owned()
            } else {
                clarp_kernel::python::repr(value)
            }
        })
    };
    for key in ["resume_session_id", "fork_session_id"] {
        match asked.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::String(id))
                if id.is_empty()
                    || clarp_kernel::native_session_name(clarp_kernel::python::strip(id)) => {}
            _ => return Err(bad("invalid session id")),
        }
    }
    let mut request = CreateAgentRequest {
        name: plain("name").unwrap_or_default(),
        test: match asked.get("test") {
            None => None,
            Some(Value::Bool(test)) => Some(*test),
            Some(_) => return Err(bad("test must be a boolean")),
        },
        backend: plain("backend").map(|backend| creation_backend(&backend)),
        cwd: plain("cwd"),
        model: text("model", "model")?,
        effort: text("effort", "effort")?,
        voice_id: plain("voice_id"),
        parent: plain("parent"),
        role: plain("role"),
        session: plain("session"),
        personality: presentation("personality"),
        avatar_symbol: presentation("avatar_symbol"),
        avatar_base64: presentation("avatar_base64"),
        avatar_path: asked.get("avatar_path").cloned(),
        mcp_servers: None,
        codex_home: plain("codex_home"),
        codex_provider: plain("codex_provider"),
        agy_home: plain("agy_home"),
        agy_provider: plain("agy_provider"),
        cloud_speech: match asked.get("cloud_speech") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(on)) => Some(*on),
            Some(_) => return Err(bad("cloud_speech must be a boolean")),
        },
    };
    let mcp_selection = || clarp_kernel::mcp::selection(asked.get("mcp_servers")).map_err(bad);
    let unavailable =
        |why: Unavailable| (StatusCode::SERVICE_UNAVAILABLE, json!({ "error": why.0 }));
    // The agent it names is started again in place; with none named a new agent is made.
    let replaces = plain("replace_sid").map(|said| said.trim().to_string());
    let replaces = replaces.filter(|said| !said.is_empty());
    // A contact asked for (`mint_contact`, `auto_contact`) goes with no other way of naming
    // the agent: started again in place, it has its own.
    if replaces.is_some()
        && let Launch::Refused(status, word) = contacts::launch(asked, None, false)
    {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
        return Err(refused(status, word, word));
    }
    let anonymous = asked.get("anonymous") == Some(&Value::Bool(true));
    if anonymous && replaces.is_some() {
        return Err(bad("anonymous launch must be fresh"));
    }
    let replacing = replaces.as_deref().and_then(|session| {
        app.fleet
            .directory()
            .by_session(session)
            .map(|member| member.record.clone())
    });
    let backend = request
        .backend
        .as_deref()
        .filter(|backend| !backend.is_empty())
        .or_else(|| replacing.as_ref().map(|record| record.backend.as_str()))
        .unwrap_or("claude");
    let model = request
        .model
        .as_deref()
        .map(clarp_kernel::python::strip)
        .unwrap_or("");
    // An agent bound to a provider of its own runs on that provider's deployments, which no
    // list of the machine's models has: any name is taken, and with none the tool takes its own.
    let parent_bound = request
        .parent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|s| {
            app.fleet
                .directory()
                .named(s)
                .is_some_and(|member| member.record.bound())
        });
    let bound = if request.codex_provider.is_some() || request.agy_provider.is_some() {
        request
            .codex_provider
            .as_deref()
            .is_some_and(|provider| !provider.trim().is_empty())
            || request
                .agy_provider
                .as_deref()
                .is_some_and(|provider| !provider.trim().is_empty())
    } else {
        replacing.as_ref().is_some_and(AgentRecord::bound) || parent_bound
    };
    if !bound
        && !model.is_empty()
        && let Some(detail) = app
            .models
            .model_error(backend, model, app.clock.now_ms())
            .await
    {
        let code = "invalid model for backend";
        let message = detail
            .strip_prefix("Invalid provider model identifier: ")
            .unwrap_or(code);
        return Err(refused(StatusCode::BAD_REQUEST, code, message));
    }
    let default_model = if bound {
        None
    } else if model.is_empty() && (replaces.is_none() || request.model.is_some()) {
        crate::models::default_for(app, backend).await
    } else {
        None
    };
    if replaces.is_some() && request.model.is_some() && model.is_empty() {
        request.model = Some(default_model.clone().unwrap_or_default());
    }
    let record = match replaces {
        Some(replaces) => {
            request.mcp_servers = mcp_selection()?;
            started_again(app, replaces, request, owner)
                .await?
                .map_err(not_made)?
        }
        None => {
            if let Some(parent) = request.parent.as_deref()
                && let Some(member) = app.fleet.directory().named(parent.trim())
            {
                member.agent.accepting_work().map_err(|why| {
                    refused(
                        StatusCode::SERVICE_UNAVAILABLE,
                        crate::agent::REMOVING_CODE,
                        &why.0,
                    )
                })?;
            }
            // A new agent may begin with a session its tool kept: taken up where it left
            // off, or from a copy of it.
            let said_cwd = request.cwd.as_deref().unwrap_or("");
            let home = crate::config::home();
            let cwd =
                crate::config::requested_working_dir(said_cwd, &home, &app.config.default_cwd)
                    .ok_or_else(|| {
                        refused(
                            StatusCode::BAD_REQUEST,
                            "cwd_not_found",
                            "cwd is not a directory",
                        )
                    })?;
            let named_session =
                |key| plain(key).is_some_and(|id| !clarp_kernel::python::strip(&id).is_empty());
            let forks = named_session("fork_session_id");
            // A fork can write its transcript while resolving the native session. Refuse a
            // bad selection before it does. Reopening an existing agent leaves its row alone.
            if forks && !named_session("resume_session_id") && asked.contains_key("mcp_servers") {
                let selection = mcp_selection()?;
                let backend = request
                    .backend
                    .as_deref()
                    .and_then(crate::fleet::non_empty)
                    .unwrap_or_else(|| "claude".into());
                tokio::task::spawn_blocking(move || {
                    crate::mcp::check(&backend, selection.as_deref())
                })
                .await
                .map_err(|error| unavailable(Unavailable::new(error.to_string())))?
                .map_err(|why| not_made(why.into()))?;
            }
            let begins = crate::past::begins(app, asked, &cwd).await?;
            let taken = match begins {
                crate::past::Begins::Afresh => {
                    if request
                        .model
                        .as_deref()
                        .is_none_or(|model| model.trim().is_empty())
                    {
                        request.model = default_model;
                    }
                    None
                }
                // An agent has that session, and the request said to open what is there.
                crate::past::Begins::Open(owner) => {
                    let directory = app.fleet.directory();
                    let Some(member) = directory.by_session(&owner) else {
                        return Err(refused(
                            StatusCode::NOT_FOUND,
                            "agent_not_found",
                            "No such agent",
                        ));
                    };
                    return Ok(made_as(app, &member.record).await);
                }
                crate::past::Begins::With {
                    helpers,
                    session,
                    turns,
                    parent,
                    model,
                } => {
                    let named = |said: &Option<String>| {
                        let said = said.as_deref();
                        said.is_some_and(|said| !said.trim().is_empty())
                    };
                    // Forked from an agent's session, it is that agent's unless the request
                    // names another.
                    if !named(&request.parent) {
                        request.parent = parent;
                    }
                    // It runs on the model the session last ran on, unless the request
                    // names one.
                    if !named(&request.model) && !model.is_empty() {
                        request.model = Some(model);
                    }
                    Some((session, turns, helpers))
                }
            };
            request.mcp_servers = mcp_selection()?;
            // Who it is when the request names no contact of its own: the first free one of
            // its tool's pool, or one minted for it (`agent_lifecycle`, `NeedsContact`). The
            // fleet chooses it in the turn that registers the agent, so that launches at once
            // never take the same one; what is refused is refused here.
            let contact = match contacts::launch(asked, None, false) {
                Launch::AsNamed if anonymous => Some(crate::fleet::ContactAsked::Anonymous),
                Launch::AsNamed => None,
                Launch::Refused(status, word) => {
                    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
                    return Err(refused(status, word, word));
                }
                Launch::Pooled(_) | Launch::Minted => Some(crate::fleet::ContactAsked::Pool {
                    mint: asked.get("mint_contact") == Some(&Value::Bool(true)),
                }),
            };
            // An agent that takes a session up has a conversation of its own, under a name
            // of its own: the session may have been another agent's conversation before, and
            // whoever read that one counts from another place. A fork's conversation goes
            // by the name of its copy, which nobody had.
            let forked = taken
                .as_ref()
                .filter(|_| forks)
                .map(|(session, _, _)| session.clone());
            let made = app
                .fleet
                .create_contacted(request, forked, contact, app.mouth.cached_voice_names().0)
                .await
                .map_err(unavailable)?;
            let record = made.map_err(not_made)?;
            if let Some((session, turns, helpers)) = taken {
                let member = app.fleet.directory().named(&record.agent_id).cloned();
                let taken = match member {
                    Some(member) => {
                        let rows = crate::past::rows_of(&record.agent_id, &session, &turns);
                        member.agent.take_up(session, rows, helpers).await
                    }
                    None => Ok(Err("the agent is gone".to_string())),
                };
                if !matches!(taken, Ok(Ok(_))) {
                    // An agent without the session it was to begin with is not what was
                    // asked for: it does not stay.
                    let why = "The session could not be taken up: no agent was made.";
                    let failed = refused(StatusCode::CONFLICT, "resume_failed", why);
                    let session = record.session.clone();
                    return Err(not_to_stay(&app.fleet, session, failed, unavailable).await);
                }
            }
            record
        }
    };
    // A contact without a picture is asked one, where the request gave the agent neither a
    // picture nor a symbol of its own (`agent_lifecycle.create`); nothing waits for it.
    let given = |key: &str| plain(key).is_some_and(|said| !said.trim().is_empty());
    if !record.is_janitor && !given("avatar_base64") && !given("avatar_symbol") {
        crate::pictures::ask(app, &record.persona, "", &record.backend).await;
    }
    Ok(made_as(app, &record).await)
}

/// What whoever makes an agent is answered: its session, its name and its row, in the
/// fields the Python Host answers with.
async fn made_as(app: &App, record: &AgentRecord) -> Value {
    let directory = app.fleet.directory();
    let row = directory
        .named(&record.agent_id)
        .map(|member| {
            // Whether its tool's account is used up is none of the fields of this answer.
            let (families, unasked) = (Families::of(&directory), crate::quota::Rows::unasked());
            agent_row(
                member,
                &AgentRowContext {
                    directory: &directory,
                    families: &families,
                    faces: &app.faces,
                    owners: &app.mouth.owners(),
                    quota: &unasked,
                    forks: &crate::conversation_forks::Named::read(),
                    at: &crate::availability::At::of(app),
                },
            )
        })
        .unwrap_or_default();
    // Two of them the Python Host answers as it stores them: a number, 0 or 1.
    let stored = ["muted", "heartbeat_enabled"];
    let agent: serde_json::Map<String, Value> = MADE_FIELDS
        .iter()
        .map(|field| {
            let value = match row[*field].as_bool() {
                Some(truth) if stored.contains(field) => json!(i32::from(truth)),
                _ => row[*field].clone(),
            };
            ((*field).to_string(), value)
        })
        .collect();
    let mut agent = agent;
    agent.insert("alive".into(), json!(true));
    agent.insert("last_activity".into(), json!(record.created_at_ms));
    if record.avatar.is_none()
        && record.avatar_symbol.is_empty()
        && !record.is_janitor
        && app.config.contact_pictures
    {
        let [named, cartesia, gemini] = crate::owner::personas(&app.mouth.owners());
        let owner = clarp_kernel::personas::Owner {
            roster: &named,
            cartesia: &cartesia,
            gemini: &gemini,
        };
        if let Some(persona) = directory.personas.named(&owner, &record.persona)
            && let Some(id) = persona["id"].as_str()
            && let Ok(Some(kept)) = app.fleet.computer_job(crate::pictures::job_id(id)).await
            && kept.job.status.is_active()
        {
            agent.insert(
                "avatar_generation_status".into(),
                json!(kept.job.status.as_str()),
            );
        }
    }
    // How it sounds and is heard, as the snapshot will show it (feature voice_profile).
    if let Some(profile) =
        crate::profile::of_session(&app.mouth, &app.ears, &directory, &record.session)
    {
        agent.insert("voice_profile".into(), profile);
    }
    json!({
        "ok": true,
        "session": record.session,
        "name": record.persona,
        "agent": agent,
    })
}

async fn create_agent(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let asked = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };
    let Some(asked) = asked.as_object() else {
        return ApiError::new(StatusCode::BAD_REQUEST, "bad json").into_response();
    };
    if let Err(why) = crate::fleet::delegations::lineage(
        &app,
        asked.get("parent").and_then(Value::as_str).unwrap_or(""),
        turn_of(&headers),
    )
    .await
    {
        return why.into_response();
    }
    let reader = crate::bound_privacy::reader_of(&app, Some(&principal), &headers).await;
    let owner = match reader {
        Ok(reader) => reader == crate::bound_privacy::Reader::Owner,
        Err(refused) => return refused.into_response(),
    };
    match make_agent_as(&app, asked, owner).await {
        Ok(made) => {
            let directory = app.fleet.directory();
            crate::process::warn_nofile_pressure_once(
                directory.members.len() + directory.janitors.len(),
            );
            Json(made).into_response()
        }
        Err((status, why)) => (status, Json(why)).into_response(),
    }
}

/// `DELETE /agents/<session>`: an agent is removed. Answered as the Python Host answers it:
/// that it is done, or that there is no such agent, in a word for the reason and in words.
async fn remove_agent(State(app): State<App>, Path(session): Path<String>) -> Response {
    match app.fleet.remove(session.clone()).await {
        Ok(true) => Json(json!({ "ok": true })).into_response(),
        Ok(false) => {
            let why = format!("No active agent session: {session}");
            let told = json!({ "error": "agent_not_found", "message": why });
            (StatusCode::NOT_FOUND, Json(told)).into_response()
        }
        Err(why) => ApiError::from(why).into_response(),
    }
}

/// An agent as another Host knew it, with the conversation it had there.
#[derive(Debug, Deserialize)]
struct ImportRequest {
    /// The agent's row in the other Host's snapshot.
    agent: Value,
    /// Where it comes from, for the record.
    from: String,
    /// The rows of its conversation, oldest first, as the other Host's `GET /log` gave them.
    turns: Vec<Value>,
    /// Its plans, each as the other Host's `GET /task-plans` gave it, with the documents of
    /// its goal as `GET /task-plan/document` gave them.
    #[serde(default)]
    plans: Vec<MovedPlan>,
    /// Its library, each artifact as the other Host's `GET /artifacts` gave it, a report
    /// with its versions as `GET /artifacts/<id>/revisions` gave them.
    #[serde(default)]
    library: Vec<MovedArtifact>,
    /// The picture it has of its own there, in base64, as `GET /avatars/<agent>` gave it.
    #[serde(default)]
    picture: Option<String>,
    /// The portraits it keeps there, each as the other Host's `GET /agent-portraits` listed
    /// it, with its picture in base64.
    #[serde(default)]
    portraits: Vec<Value>,
}

/// An artifact that comes with an agent.
#[derive(Debug, Deserialize)]
struct MovedArtifact {
    artifact: Value,
    #[serde(default)]
    revisions: Vec<Value>,
}

/// A plan that comes with an agent.
#[derive(Debug, Deserialize)]
pub struct MovedPlan {
    pub(crate) plan: Value,
    #[serde(default)]
    pub(crate) events: Option<Vec<clarp_kernel::goals::ledger::Event>>,
    #[serde(default)]
    pub(crate) documents: Vec<Value>,
}

/// An agent made for what then failed does not stay. Where it cannot be let go, that is
/// what the caller is told, in the store's words: an agent is there that should not be, and
/// the failure that came first is no longer the whole of it.
pub(crate) async fn not_to_stay<E>(
    fleet: &FleetHandle,
    session: String,
    failed: E,
    told: impl FnOnce(Unavailable) -> E,
) -> E {
    match fleet.remove(session).await {
        Ok(_) => failed,
        Err(unavailable) => told(unavailable),
    }
}

/// Takes an agent over from another Host: who it is, the conversation it had, and the tool's
/// session, which its next turn here continues.
async fn import_agent(
    State(app): State<App>,
    Json(request): Json<ImportRequest>,
) -> Result<Json<Value>, ApiError> {
    crate::admin::movable(&request.agent)
        .map_err(|why| ApiError::new(StatusCode::CONFLICT, why))?;
    let field = |name: &str| request.agent[name].as_str().unwrap_or("").to_string();
    let backend_session = Some(field("backend_session_id")).filter(|session| !session.is_empty());
    let mut avatar_not_carried = None;
    let avatar = match clarp_kernel::personas::picture(request.picture.as_deref().unwrap_or("")) {
        Ok(Some((bytes, digest))) => {
            match app.blobs.put(&crate::fleet::picture_name(&digest), &bytes) {
                Ok(()) => Some(digest),
                Err(_) => {
                    avatar_not_carried = Some("could not be stored");
                    None
                }
            }
        }
        Ok(None) => None,
        Err(why) => {
            avatar_not_carried = Some(if why == clarp_kernel::personas::AVATAR_TOO_LARGE {
                "too large"
            } else {
                "unreadable"
            });
            None
        }
    };
    // The portraits it keeps, the one it wears among them: that one is known by its
    // picture, which is the agent's. One whose picture cannot be read, or is no picture,
    // is left behind: the agent arrives, with the face it was sent with. A portrait whose
    // picture another has is that portrait, and no more are taken than an agent keeps.
    let mut portraits: Vec<Portrait> = Vec::new();
    let mut pictures: Vec<(String, Vec<u8>)> = Vec::new();
    for moved in &request.portraits {
        let said = |key: &str| moved[key].as_str().unwrap_or("").to_string();
        let Ok(Some((bytes, digest))) = clarp_kernel::personas::picture(&said("picture")) else {
            continue;
        };
        let Some(kind) = kept_portraits::picture_kind(&bytes) else {
            continue;
        };
        let twice = portraits.iter().any(|kept| kept.sha256 == digest);
        if said("portrait_id").is_empty() || twice || portraits.len() >= kept_portraits::MOST {
            continue;
        }
        portraits.push(Portrait {
            portrait_id: said("portrait_id"),
            media_asset_id: Some(said("media_asset_id")).filter(|asset| !asset.is_empty()),
            sha256: digest.clone(),
            mime_type: kind.to_string(),
            created_by: said("created_by"),
            created_at: moved["created_at"].as_i64().unwrap_or(0),
        });
        pictures.push((crate::fleet::picture_name(&digest), bytes));
    }
    let record = AgentRecord {
        portraits,
        agent_id: field("agent_id"),
        session: field("session"),
        persona: field("persona"),
        backend: field("backend"),
        cwd: field("cwd"),
        model: field("model"),
        effort: field("effort"),
        // The conversation keeps its name: it is the tool's session, which goes on.
        conversation_id: backend_session.clone().unwrap_or_default(),
        created_at_ms: app.clock.now_ms(),
        // An agent that was muted or put away stays so where it goes, and keeps its voice
        // and its heartbeat (which the Python Host writes as a number).
        muted: request.agent["muted"] == true,
        heartbeat_enabled: matches!(request.agent["heartbeat_enabled"].as_i64(), Some(1))
            || request.agent["heartbeat_enabled"] == true,
        archived_at_ms: request.agent["archived_at"].as_i64(),
        archived_by: request.agent["archived_at"]
            .as_i64()
            .and_then(|_| serde_json::from_value(request.agent["archived_by"].clone()).ok()),
        voice_id: field("voice_id"),
        // A helper stays a helper, as its work stood. The agent that made it is named by
        // its id, whether or not it is on this Host.
        role: Some(field("role"))
            .filter(|role| role == "helper")
            .unwrap_or_default(),
        // A chat that was a helper's stays one where it goes (issue 777).
        helper_chat: request.agent["helper_chat"] == true,
        parent_agent_id: Some(field("parent_agent_id")).filter(|parent| !parent.is_empty()),
        helper_state: Some(field("helper_state")).filter(|state| !state.is_empty()),
        // Who it is there comes with it: its symbol, how it speaks (which the tool that
        // moves it reads off the persona of its name there), and its own picture.
        avatar_symbol: field("avatar_symbol"),
        personality: field("personality").trim().to_string(),
        avatar,
        ..AgentRecord::default()
    };
    // Its portfolio pictures are kept before the agent that names them.
    for (name, bytes) in &pictures {
        let kept = app.blobs.put(name, bytes);
        kept.map_err(|error| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, error.to_string()))?;
    }
    let rows: Vec<ImportedRow> = request
        .turns
        .into_iter()
        .filter_map(|row| {
            let id = row["id"].as_str()?.to_string();
            let ts_ms = row["timestamp"]
                .as_str()
                .and_then(wire::from_iso)
                .unwrap_or(0);
            Some(ImportedRow { id, ts_ms, row })
        })
        .collect();
    let crate::fleet::Adopted {
        member,
        cwd_created,
    } = app
        .fleet
        .adopt(record)
        .await?
        .map_err(|why| ApiError::new(StatusCode::CONFLICT, why))?;
    let outcome = member
        .agent
        .import(request.from.clone(), backend_session, rows)
        .await;
    let imported = match outcome {
        Ok(Ok(imported)) => imported,
        failed => {
            // Nothing of the conversation was written. An agent without its past is not what
            // was asked for: it does not stay.
            let failed = match failed {
                Ok(Err(why)) => ApiError::new(StatusCode::CONFLICT, why),
                Err(unavailable) => unavailable.into(),
                Ok(Ok(_)) => ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "the move failed"),
            };
            let session = member.record.session.clone();
            return Err(not_to_stay(&app.fleet, session, failed, ApiError::from).await);
        }
    };
    // Then what it made and asked, and what it is committed to. An agent that arrives
    // without its library or its goals is not the agent that was asked for: it does not
    // stay either. The library first: a plan is shown as an artifact, and finds the one it
    // had.
    let library: Vec<(Value, Vec<Value>)> = request
        .library
        .into_iter()
        .map(|moved| (moved.artifact, moved.revisions))
        .collect();
    let elsewhere = library.iter().find_map(|(artifact, _)| {
        let id = artifact["artifact_id"].as_str()?;
        let directory = app.fleet.directory();
        let has = |other: &&Arc<Member>| {
            other.record.agent_id != member.record.agent_id
                && other.agent.view().books.artifacts.any(id).is_some()
        };
        directory.members.iter().find(has).map(|_| id.to_string())
    });
    let plans = request.plans;
    let taken = match elsewhere {
        Some(id) => Ok(Err(format!(
            "another agent on this Host has an artifact with the id {id}"
        ))),
        None => member.agent.take_library(library).await,
    };
    let taken = match taken {
        Ok(Ok(artifacts)) => match member.agent.take_plans(request.from, plans).await {
            Ok(Ok(plans)) => Ok(Ok((artifacts, plans))),
            Ok(Err(why)) => Ok(Err(why)),
            Err(unavailable) => Err(unavailable),
        },
        Ok(Err(why)) => Ok(Err(why)),
        Err(unavailable) => Err(unavailable),
    };
    let (artifacts, plans) = match taken {
        Ok(Ok(taken)) => taken,
        failed => {
            let failed = match failed {
                Ok(Err(why)) => ApiError::new(StatusCode::CONFLICT, why),
                Err(unavailable) => unavailable.into(),
                Ok(Ok(_)) => ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "the move failed"),
            };
            let session = member.record.session.clone();
            return Err(not_to_stay(&app.fleet, session, failed, ApiError::from).await);
        }
    };
    // The actor put the move hold in the same journal append as the conversation.
    let mut answer = json!({
        "ok": true,
        "session": member.record.session,
        "agent_id": member.record.agent_id,
        "imported": imported,
        "artifacts": artifacts,
        "plans": plans,
        "held": true,
    });
    if let Some(why) = avatar_not_carried {
        answer["avatar_not_carried"] = json!(why);
    }
    if cwd_created {
        answer["cwd_created"] = json!(member.record.cwd);
    }
    Ok(Json(answer))
}

// ---- a conversation --------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct LogQuery {
    session: String,
    limit: Option<usize>,
    after_revision: Option<u64>,
    before: Option<String>,
    view: Option<String>,
    /// `0`, `false` or `no`: without what a watcher or the Host's own routine began.
    include_automated: Option<String>,
    /// `0`, `false` or `no`: with one header for a row's tools instead of every card whole.
    include_tool_details: Option<String>,
    /// `1`, `true` or `yes`: cap page row bytes at 256 KiB and preview rows over 128 KiB (issue 881).
    budget: Option<String>,
    coordination: Option<String>,
    coordination_read: Option<String>,
    /// What a client asks of its sends' delivery (send_delivery_state).
    delivery_since: Option<String>,
    delivery_until: Option<String>,
    delivery_stop_generation: Option<String>,
    delivery_bootstrap: Option<String>,
    delivery_runtime_release: Option<String>,
    delivery_runtime_instance: Option<String>,
}

async fn log(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<LogQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let owner_reader = is_owner_reader(&principal, &headers);
    let no_delivery_params = query.delivery_since.is_none()
        && query.delivery_until.is_none()
        && query.delivery_stop_generation.is_none()
        && query.delivery_bootstrap.is_none()
        && query.delivery_runtime_release.is_none()
        && query.delivery_runtime_instance.is_none();
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let after_revision = query.after_revision.filter(|rev| *rev > 0);
    let cache_key = if owner_reader
        && no_delivery_params
        && let Some(member) = app.anyone(&query.session)
    {
        let view = member.agent.view();
        if !view.glanced
            && member
                .agent
                .kept_while_opening(&member.record.agent_id)
                .is_empty()
        {
            let directory = app.fleet.directory();
            let mutation_epoch = app.snapshot_cache.mutation_epoch.load(Ordering::Acquire);
            let limit = query.limit.unwrap_or(100).clamp(1, 5_000);
            let include_automated = !query
                .include_automated
                .as_deref()
                .is_some_and(|said| matches!(said.to_lowercase().as_str(), "0" | "false" | "no"));
            let include_tool_details = !query
                .include_tool_details
                .as_deref()
                .is_some_and(|said| matches!(said.to_lowercase().as_str(), "0" | "false" | "no"));
            let budget = query
                .budget
                .as_deref()
                .is_some_and(|said| matches!(said.to_lowercase().as_str(), "1" | "true" | "yes"));
            Some((
                LogCacheKey {
                    agent_id: member.record.agent_id.clone(),
                    limited,
                    mutation_epoch,
                    head_revision: view.status.head_revision,
                    after_revision,
                    limit,
                    before: query.before.clone(),
                    view_param: query
                        .view
                        .as_deref()
                        .map(python::strip)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    include_automated,
                    include_tool_details,
                    budget,
                    coordination: query.coordination.clone(),
                    coordination_read: query.coordination_read.clone(),
                },
                member,
                view,
                directory,
            ))
        } else {
            None
        }
    } else {
        None
    };
    if let Some((key, _, view, directory)) = &cache_key {
        let hit = {
            let entries = app
                .log_cache
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries
                .iter()
                .find(|entry| {
                    entry.key == *key
                        && weak_arc_eq(&entry.view, view)
                        && weak_arc_eq(&entry.directory, directory)
                })
                .map(|entry| (entry.etag.clone(), entry.exact_digest, entry.body.clone()))
        };
        if let Some((etag, exact_digest, body)) = hit {
            if if_none_match_hits(&headers, &etag) {
                return Ok(crate::tagged::not_modified(&etag));
            }
            return Ok(cached_snapshot_response(&etag, exact_digest, body));
        }
    }
    let answer = log_answer(&app, query).await?;
    if let Some((key, member, view, directory)) = cache_key {
        let mut serialized = Vec::with_capacity(32 * 1024);
        let serialized_ok = serde_json::to_writer(&mut serialized, &answer).is_ok();
        drop(answer);
        if !serialized_ok {
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to serialize log response",
            ));
        }
        if serialized.capacity() > serialized.len() + serialized.len() / 8 {
            serialized.shrink_to_fit();
        }
        let bytes = axum::body::Bytes::from(serialized);
        if bytes.len() <= LOG_CACHE_MAX_BYTES {
            let caller = crate::tagged::Caller {
                reader: crate::bound_privacy::Reader::Owner,
                limited,
            };
            let digested = if bytes.len() < LOG_INLINE_DIGEST_MAX {
                let raw = crate::tagged::tag_raw(&caller, &bytes);
                Some((crate::tagged::hex16(&raw), crate::tagged::ExactDigest(raw)))
            } else {
                let hashed = bytes.clone();
                crate::packed::run_heavy(move || {
                    let raw = crate::tagged::tag_raw(&caller, &hashed);
                    (crate::tagged::hex16(&raw), crate::tagged::ExactDigest(raw))
                })
                .await
            };
            if let Some((etag, exact_digest)) = digested {
                let post_view = member.agent.view();
                let view_ok = Arc::ptr_eq(&post_view, &view)
                    || (!post_view.glanced
                        && post_view.broken.is_none()
                        && post_view.status.head_revision == key.head_revision
                        && post_view.status.live.is_none()
                        && post_view.status.queue_depth == 0);
                let still_clean = view_ok
                    && Arc::ptr_eq(&app.fleet.directory(), &directory)
                    && app.snapshot_cache.mutation_epoch.load(Ordering::Acquire)
                        == key.mutation_epoch
                    && member
                        .agent
                        .kept_while_opening(&member.record.agent_id)
                        .is_empty();
                if still_clean {
                    let mut entries = app
                        .log_cache
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    entries.retain(|entry| {
                        entry.view.strong_count() > 0
                            && entry.directory.strong_count() > 0
                            && !(entry.key.agent_id == key.agent_id
                                && entry.key.limited == key.limited
                                && entry.key.after_revision == key.after_revision
                                && entry.key.limit == key.limit
                                && entry.key.before == key.before
                                && entry.key.view_param == key.view_param
                                && entry.key.include_automated == key.include_automated
                                && entry.key.include_tool_details == key.include_tool_details
                                && entry.key.budget == key.budget
                                && entry.key.coordination == key.coordination
                                && entry.key.coordination_read == key.coordination_read)
                    });
                    let mut total_bytes: usize = entries.iter().map(|entry| entry.body.len()).sum();
                    while entries.len() >= LOG_CACHE_MAX
                        || total_bytes.saturating_add(bytes.len()) > LOG_CACHE_TOTAL_MAX_BYTES
                    {
                        if entries.is_empty() {
                            break;
                        }
                        let evicted = entries.remove(0);
                        total_bytes = total_bytes.saturating_sub(evicted.body.len());
                    }
                    entries.push(CachedLogEntry {
                        key,
                        view: Arc::downgrade(&post_view),
                        directory: Arc::downgrade(&directory),
                        etag: etag.clone(),
                        exact_digest,
                        body: bytes.clone(),
                    });
                }
                if if_none_match_hits(&headers, &etag) {
                    return Ok(crate::tagged::not_modified(&etag));
                }
                return Ok(cached_snapshot_response(&etag, exact_digest, bytes));
            }
        }
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()));
    }
    Ok(Json(answer).into_response())
}

/// The answer to `GET /log` with this query.
async fn log_answer(app: &App, query: LogQuery) -> Result<Value, ApiError> {
    if let Some((low, high)) = crate::pairs::parse_pair_session(&query.session) {
        let limit = query.limit.unwrap_or(100).clamp(1, 5_000);
        let after_revision = query.after_revision.filter(|revision| *revision > 0);
        let include_tool_details = !query
            .include_tool_details
            .as_deref()
            .is_some_and(|said| matches!(said.to_lowercase().as_str(), "0" | "false" | "no"));
        return crate::pairs::log(
            app,
            &low,
            &high,
            limit,
            after_revision,
            query.before.as_deref(),
            include_tool_details,
        )
        .await;
    }
    let mode =
        clarp_kernel::hidden_coordination::Mode::parse(query.coordination.as_deref().unwrap_or(""))
            .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    use clarp_kernel::chat_view::View;
    let view = query
        .view
        .as_deref()
        .map(python::strip)
        .filter(|raw| !raw.is_empty())
        .map(|raw| {
            View::parse(raw).ok_or_else(|| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "view must be conversation or session",
                )
            })
        })
        .transpose()?;
    let Some(member) = app.anyone(&query.session) else {
        // An agent the Host does not have has no conversation: the answer is the one for an
        // agent that has not said anything yet, and not an error.
        let home = std::env::var("HOME").unwrap_or_default();
        return Ok(wire::no_conversation(&home));
    };
    let limit = query.limit.unwrap_or(100).clamp(1, 5_000);
    let include_automated = !query
        .include_automated
        .as_deref()
        .is_some_and(|said| matches!(said.to_lowercase().as_str(), "0" | "false" | "no"));
    // A helper's chat holds the turns other agents give it as its conversation (issue 745). The
    // actor keeps a chat once read so a helper's, whatever the agent's role becomes.
    let which = Which::chat(include_automated).of_helper(member.record.is_helper_chat());
    // Only an agent that can leave a note for its user has rows for the agents.
    let hides = coordination::can_leave_note(
        &member.record.agent_id,
        Some(&member.record.backend),
        app.turns.has_key(),
    );
    let directory = app.fleet.directory();
    let policy = mode
        .map(|mode| crate::hidden_coordination::policy(&directory, &member.record.agent_id, mode));
    let which = if hides && policy.is_some_and(|policy| policy.hidden) {
        which.hide_coordination()
    } else {
        which
    };
    let which = if view == Some(View::Conversation) {
        which.conversation_view(hides)
    } else {
        which
    };
    // "After revision 0" is how a client that has nothing yet asks: it gets the newest page.
    let after = query.after_revision.filter(|revision| *revision > 0);
    let older = query.before.is_some();
    let (page, replace) = if let Some(revision) = after {
        let page = member.agent.after(revision, limit, which).await?;
        // A client that holds another conversation must drop what it has.
        let replace = page.ended_for(revision);
        (page, replace)
    } else if let Some(id) = query.before {
        let older = member.agent.before(id, limit, which).await?;
        if policy.is_some() && older.is_none() {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "unknown history cursor",
            ));
        }
        (older.unwrap_or_default(), false)
    } else {
        (member.agent.tail(limit, which).await?, false)
    };
    // A send kept while the agent is opened is where its send will put it (issue 935).
    let page = if older {
        page
    } else {
        with_kept(&member, page, after).await
    };
    // This view may have advanced since the actor returned the page. It only
    // supplies conversation identity. The page owns the cursor for its rows.
    let status = &member.agent.view().status;
    let replace = replace
        || (after.is_some()
            && policy.is_some_and(|policy| {
                policy.replaces(query.coordination_read.as_deref().unwrap_or(""))
            }));
    let mut answer = wire::log_response(&member.record, status, &page, replace, hides);
    if let Some(policy) = policy {
        answer["coordination"] = json!(policy);
    }
    crate::hidden_coordination::gaps(&mut answer, &page, &directory);
    answer["includes_automated"] = json!(include_automated);
    let no = |said: &Option<String>| {
        let said = said.as_deref().map(str::to_lowercase);
        matches!(said.as_deref(), Some("0" | "false" | "no"))
    };
    if no(&query.include_tool_details) {
        wire::without_tool_details(&mut answer);
    }
    // The delivery of the user sends: their rows, the scope and the generation, and a page of
    // the feed where the client asks for one. This Host owns its turns itself: it answers in
    // the in-process mode, under an instance of this start of the Host.
    let asked = |name: &str| match name {
        "delivery_since" => query.delivery_since.as_deref(),
        "delivery_until" => query.delivery_until.as_deref(),
        "delivery_stop_generation" => query.delivery_stop_generation.as_deref(),
        "delivery_bootstrap" => query.delivery_bootstrap.as_deref(),
        "delivery_runtime_release" => query.delivery_runtime_release.as_deref(),
        "delivery_runtime_instance" => query.delivery_runtime_instance.as_deref(),
        _ => None,
    };
    let delivery = clarp_kernel::delivery::Query::read(asked)
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    let scope = clarp_kernel::delivery::Scope {
        server_id: app.server_id.clone(),
        agent_id: member.record.agent_id.clone(),
        release: clarp_kernel::delivery::IN_PROCESS_RELEASE.to_string(),
        instance: app.hub.epoch().to_string(),
    };
    let turns = match answer["turns"].take() {
        Value::Array(turns) => turns,
        _ => Vec::new(),
    };
    let (turns, fields) = member.agent.delivery(turns, delivery, scope).await?;
    answer["turns"] = Value::Array(turns);
    if let Some(answer) = answer.as_object_mut() {
        answer.extend(fields);
    }
    // The other agents a row names are named as the roster has them now.
    let directory = app.fleet.directory();
    wire::roster_names(&mut answer, &|agent_id| directory.shown_as(agent_id));
    if let Some(view) = view
        && !answer["missing"].as_bool().unwrap_or_default()
    {
        answer["view"] = json!(view);
    }
    // The chat list's line of this chat as the Host has it now, made as the snapshot's row
    // makes it (feature `chat_preview_parts`): an app that read the chat shows it on the chat's
    // row and makes no line of its own.
    let mut line = preview_fields(&directory, &member);
    answer["last_message"] = line["last_message"].take();
    answer["last_message_preview"] = line["last_message_preview"].take();
    // Roll up descendant helper turn tokens and cost onto the parent turn's row (issue 903).
    let helper_costs = crate::usage::helper_turn_costs(app, &member.record.agent_id).await;
    if !helper_costs.is_empty()
        && let Some(rows) = answer["turns"].as_array_mut()
    {
        for row in rows.iter_mut() {
            let Some(turn_obj) = row.get_mut("turn").and_then(Value::as_object_mut) else {
                continue;
            };
            let Some(turn_id) = turn_obj.get("turn_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(hc) = helper_costs.get(turn_id) else {
                continue;
            };
            let own_in = turn_obj
                .get("tokens_in")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let own_out = turn_obj
                .get("tokens_out")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let own_cost = turn_obj.get("cost_usd").and_then(Value::as_f64);
            turn_obj.insert("helper_turns".to_owned(), json!(hc.helper_turns));
            turn_obj.insert("helper_tokens_in".to_owned(), json!(hc.helper_tokens_in));
            turn_obj.insert("helper_tokens_out".to_owned(), json!(hc.helper_tokens_out));
            if let Some(cost) = hc.helper_cost_usd {
                turn_obj.insert("helper_cost_usd".to_owned(), json!(cost));
            }
            turn_obj.insert(
                "total_tokens_in".to_owned(),
                json!(own_in.saturating_add(hc.helper_tokens_in)),
            );
            turn_obj.insert(
                "total_tokens_out".to_owned(),
                json!(own_out.saturating_add(hc.helper_tokens_out)),
            );
            if let Some(total_cost) = match (own_cost, hc.helper_cost_usd) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
            } {
                turn_obj.insert("total_cost_usd".to_owned(), json!(total_cost));
            }
        }
    }
    let budget = query
        .budget
        .as_deref()
        .is_some_and(|said| matches!(said.to_lowercase().as_str(), "1" | "true" | "yes"));
    if budget {
        wire::apply_log_budget(&mut answer, after.is_some());
    }
    Ok(answer)
}

/// A page of an agent that is still being opened, with the plain send of the owner's kept for it
/// meanwhile (`crate::accepted`, issue 935) where the agent's own send will put it: the first one
/// kept for an agent whose glance takes a send at once starts its turn, and is the newest row of
/// its conversation; every other one waits, and is in its queue (`queue`), placed against the same
/// glance. Each kept send is in one of the two, never in neither: an app that finds a waiting send
/// of its own in neither takes it for one deleted. Its revision is above every revision the log
/// had and below every one the agent's opening writes: the row its send then writes, with the same
/// id, comes after it for a client that holds it.
async fn with_kept(
    member: &Member,
    mut page: clarp_actor::conversation::Page,
    after: Option<u64>,
) -> clarp_actor::conversation::Page {
    // Placed against the glance itself, as its queue places the others (`queue`).
    if member.agent.glance_takes_at_once().await != Some(true) {
        return page;
    }
    let kept = member.agent.kept_while_opening(&member.record.agent_id);
    let Some(first) = kept.into_iter().next() else {
        return page;
    };
    let id = first.message.id.clone();
    if page.entries.iter().any(|row| row.entry.id() == id)
        || matches!(member.agent.row(id).await, Ok(Some(_)))
    {
        return page;
    }
    let revision = page.head_revision + 1;
    if after.is_some_and(|after| revision <= after) {
        return page;
    }
    let ts_ms = page.entries.last().map_or(first.at_ms, |row| {
        first.at_ms.max(row.ts_ms.saturating_add(1))
    });
    page.entries.push(clarp_actor::conversation::Versioned::of(
        clarp_kernel::conversation::Entry::Message(first.message),
        revision,
        ts_ms,
    ));
    page.latest_revision = page.latest_revision.max(revision);
    page.head_revision = page.head_revision.max(revision);
    page
}

/// `GET /message-tool-details?session=&message_id=`: the cards of one row whole, for an app
/// that was given their header and is asked to open them.
async fn tool_details(
    State(app): State<App>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let said = |name: &str| query.get(name).map_or("", |given| given.trim());
    let (session, message_id) = (said("session"), said("message_id"));
    if session.is_empty() || message_id.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "session and message_id required",
        ));
    }
    let none = || ApiError::new(StatusCode::NOT_FOUND, "message not found");
    let member = app.anyone(session).ok_or_else(none)?;
    let version = member.agent.row(message_id.to_string()).await?;
    let row = wire::row(&version.ok_or_else(none)?);
    Ok(Json(json!({
        "message_id": message_id,
        "tools": row["tools"],
        "display_cells": row["display_cells"],
    })))
}

/// `GET /agents/{session}/cost`: daily own + helper token and cost rollup for one agent
/// (feature `turn_helper_cost`, issue 903).
async fn agent_cost(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Path(session): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    ) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "full device access required",
        ));
    }
    let member = app
        .anyone(session.trim())
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "agent not found"))?;
    let mut cost = crate::usage::daily_cost_for_agent(&app, &member.record.agent_id).await;
    cost["session"] = json!(member.record.session);
    Ok(Json(cost))
}

/// `GET /agents/{session}/diff`: structured git diff of the agent's worktree against its base
/// (feature `review_diff`, issue 872).
async fn agent_diff(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Path(session): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<crate::review_diff::DiffResponse>, ApiError> {
    if matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    ) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "full device access required",
        ));
    }
    let member = app
        .anyone(session.trim())
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "agent not found"))?;
    let base = match query.get("base").map(String::as_str) {
        Some(raw) if !raw.trim().is_empty() => Some(
            crate::review_diff::valid_base_ref(raw)
                .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid base ref"))?,
        ),
        _ => None,
    };
    let diff = crate::review_diff::compute(&member.record.cwd, base).await;
    Ok(Json(diff))
}

/// `POST /agents/{session}/diff-comments`: formats owner review line comments into one message
/// naming each file and line and sends it to the agent (feature `review_diff`, issue 872).
async fn agent_diff_comments(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(session): Path<String>,
    Json(request): Json<crate::review_diff::DiffCommentsRequest>,
) -> Result<Json<Value>, ApiError> {
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let member = app
        .member(session.trim())
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "agent not found"))?;
    by.require_readable(&member.record)?;
    let valid_count = request
        .comments
        .iter()
        .filter(|c| !c.path.trim().is_empty() && !c.body.trim().is_empty())
        .count();
    if valid_count == 0 {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "at least one line comment with path and body is required",
        ));
    }
    let text =
        crate::review_diff::format_comments_message(request.summary.as_deref(), &request.comments);
    let message_id = format!("u-{}", ids::uuid());
    let message = Message {
        id: message_id.clone(),
        text,
        origin: Origin::User,
        trace_id: Some(ids::hex(8)),
        sender: None,
        client: None,
        ..Message::default()
    };
    let sent = member.agent.send(message, Admission::Queue).await?;
    Ok(Json(json!({
        "ok": true,
        "session": member.record.session,
        "agent_id": member.record.agent_id,
        "comment_count": valid_count,
        "message_id": message_id,
        "queued": sent.queued,
    })))
}

/// `GET /log-row?session=&id=`: one conversation row whole, as a page without `budget=1` would
/// answer it, with its `revision` (feature `log_budget`, issue 881).
async fn log_row(
    State(app): State<App>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let said = |name: &str| query.get(name).map_or("", |given| given.trim());
    let (session, id) = (said("session"), said("id"));
    if session.is_empty() || id.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "session and id required",
        ));
    }
    let none = || ApiError::new(StatusCode::NOT_FOUND, "row not found");
    let member = app.anyone(session).ok_or_else(none)?;
    let version = member.agent.row(id.to_string()).await?.ok_or_else(none)?;
    let revision = version.revision;
    let row = wire::row(&version);
    let directory = app.fleet.directory();
    let mut wrapper = json!({ "turns": [row] });
    wire::roster_names(&mut wrapper, &|agent_id| directory.shown_as(agent_id));
    let row = wrapper["turns"][0].take();
    Ok(Json(json!({
        "session": member.record.session,
        "agent_id": member.record.agent_id,
        "id": id,
        "revision": revision,
        "row": row,
    })))
}

// ---- the commands ----------------------------------------------------------------------------

/// The short name an app gives itself on a send (`desktop`), when it is one: lower case
/// letters, digits and hyphens, at most 32.
fn client_name(given: &str) -> Option<String> {
    let name = given.trim().to_lowercase();
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let fits = name.chars().count() <= 32
        && name.chars().next().is_some_and(plain)
        && name.chars().all(|c| plain(c) || c == '-');
    fits.then_some(name)
}

/// The name of the sender a message names: its session or id.
fn sender_named(named: Option<&Value>) -> Option<&str> {
    match named? {
        Value::String(name) => Some(name.as_str()),
        Value::Object(fields) => fields
            .get("session")
            .or_else(|| fields.get("agent_id"))
            .and_then(Value::as_str),
        _ => None,
    }
}

/// The id of the sender a message names, when it is an agent of this Host (or a janitor);
/// empty otherwise: an agent of another Host, or none.
fn sender_known(app: &App, named: Option<&Value>) -> String {
    let Some(name) = sender_named(named).map(python::strip) else {
        return String::new();
    };
    let directory = app.fleet.directory();
    directory
        .anyone(name)
        .map(|member| member.record.agent_id.clone())
        .unwrap_or_default()
}

/// The agent of this Host with this id, as the sender of a message.
fn sender_by_id(app: &App, agent_id: &str) -> Option<Sender> {
    let directory = app.fleet.directory();
    let mut everyone = directory.members.iter().chain(directory.janitors.iter());
    let member = everyone.find(|member| member.record.agent_id == agent_id)?;
    Some(Sender {
        agent_id: member.record.agent_id.clone(),
        name: member.record.persona.clone(),
        session: member.record.session.clone(),
    })
}

/// Who wrote a message that says it comes from another agent.
pub(crate) fn sender(app: &App, named: Option<&Value>) -> Option<Sender> {
    let directory = app.fleet.directory();
    let name = python::strip(sender_named(named)?);
    if name.is_empty() {
        return None;
    }
    // An agent of the roster, or a janitor: a janitor's own turn may write to an agent.
    let known = directory.anyone(name);
    Some(match known {
        Some(member) => Sender {
            agent_id: member.record.agent_id.clone(),
            name: member.record.persona.clone(),
            session: member.record.session.clone(),
        },
        // An agent of another Host: all that is known of it is the name it gave.
        None => Sender {
            agent_id: name.to_string(),
            name: String::new(),
            session: name.to_string(),
        },
    })
}

async fn send(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Json(request): Json<SendRequest>,
) -> Response {
    let mut made = match made_by(&app, &principal, &headers, &request).await {
        Ok(made) => made,
        Err(why) => return why.into_response(),
    };
    let user_send = !made.peer
        && made.turn.is_none()
        && sender_named(request.sender.as_ref()).is_none_or(|name| python::strip(name).is_empty())
        && coordination::origin(
            request.origin.as_deref(),
            &coordination::Principal::default(),
            false,
        ) == "user";
    made.text_chat = user_send
        && !principal.is_agent_request(&headers)
        && crate::text_turn_ack::is_text(&request);
    let mut agent_id = String::new();
    if user_send {
        let asked = python::strip(&request.session);
        let asked = if asked.is_empty() {
            addressed::DEFAULT_SESSION
        } else {
            asked
        };
        if let Some(member) = app.member(asked) {
            agent_id.clone_from(&member.record.agent_id);
        }
    }
    let response = sent_from(
        &app,
        &principal,
        request,
        &made,
        user_send.then_some(&mut agent_id),
    )
    .await;
    if user_send && response.status().is_client_error() {
        app.experience.refused(&agent_id, app.clock.now_ms());
    }
    response
}

/// Who made a send beyond what its body says: the turn whose token it presents, a peer Host
/// that names itself, and whether it named its trace (the Python Host's PR 482).
async fn made_by(
    app: &App,
    principal: &Principal,
    headers: &HeaderMap,
    request: &SendRequest,
) -> Result<crate::coordination::Made, ApiError> {
    let named = request.trace_id.as_deref().map(python::strip);
    let trace_named = named.is_some_and(|trace| !trace.is_empty());
    let agent = *principal == Principal::Tools;
    let peer = !agent && crate::coordination::from_a_peer(headers);
    let owner_token = has_owner_token(app, principal);
    let made =
        crate::coordination::made(app, turn_of(headers), peer, trace_named, owner_token).await?;
    if agent && !matches!(made.turn, Some((_, Some(_)))) {
        eprintln!(
            "clarp-host: unattributed agent send to {:?} (sender={:?})",
            request.session, request.sender
        );
    }
    Ok(made)
}

/// `POST /orchestrator/route-delegation`: a message the app could not tell the agent of. It
/// is a send that asks the router of spoken messages.
async fn route_delegation(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Json(mut request): Json<SendRequest>,
) -> Response {
    request.orchestrator_fallback = Some(true);
    let made = match made_by(&app, &principal, &headers, &request).await {
        Ok(made) => made,
        Err(why) => return why.into_response(),
    };
    sent_from(&app, &principal, request, &made, None).await
}

/// A message from an app: one that carries its call goes to the agent of the call that can
/// take speech, whoever it names; then it is a message like any other.
async fn sent_from(
    app: &App,
    principal: &Principal,
    mut request: SendRequest,
    made: &crate::coordination::Made,
    mut recipient: Option<&mut String>,
) -> Response {
    let voice = crate::voice_timeline::Sent::read(&request);
    let call_id: String = python::strip(request.call_id.as_deref().unwrap_or(""))
        .chars()
        .take(64)
        .collect();
    // `/send` passes the start's door once its own agent is open (`crate::start`). One that
    // belongs to a call asks the calls themselves, which a start recovers last: it waits until
    // they are recovered, and never sees a call half put back (issue 935).
    if !call_id.is_empty() || request.call_opening.is_some() {
        app.start.reached(crate::start::Stage::Started).await;
    }
    if let Some(opening) = request.call_opening.take()
        && !python::strip(&request.text).is_empty()
    {
        if !opening["token"].is_string() || call_id.is_empty() {
            return ApiError::new(StatusCode::BAD_REQUEST, "bad call_opening").into_response();
        }
        let owner = match crate::calls::caller(principal) {
            Ok(owner) => owner,
            Err(why) => return why.into_response(),
        };
        let trace = request
            .trace_id
            .as_deref()
            .map(python::strip)
            .filter(|s| !s.is_empty())
            .map_or_else(|| ids::hex(8), str::to_owned);
        let message = request
            .client_msg_id
            .as_deref()
            .map(python::strip)
            .filter(|s| !s.is_empty())
            .unwrap_or(&trace)
            .to_owned();
        let change = crate::calls::opening::Change::Greeting {
            body: &opening,
            message: &message,
            trace: &trace,
            session: &request.session,
            call: &call_id,
        };
        let result = match app.calls.greeting(app, &owner, change).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(refused)) => {
                return (
                    StatusCode::from_u16(refused.status).unwrap_or(StatusCode::CONFLICT),
                    Json(refused.body),
                )
                    .into_response();
            }
            Err(failed) => return ApiError::from(failed).into_response(),
        };
        request.force_session = Some(true);
        request.trace_id = Some(trace);
        request.client_msg_id = Some(message.clone());
        let binding = (result["route"] == "greeting").then(|| {
            (
                result["opening"]["ring_id"].as_str().unwrap_or(""),
                message.as_str(),
                result["opening"]["epoch"].as_u64().unwrap_or(1),
            )
        });
        let sent = send_as(app, request, false, binding, made, recipient).await;
        if result["route"] == "greeting"
            && let Some(id) = result["opening"]["ring_id"].as_str()
        {
            let admitted = app
                .calls
                .greeting_admitted(app, id, &message, sent.is_ok())
                .await;
            if let Err(why) = admitted {
                app.fleet.unkept("opening", &why.0);
            }
        }
        return match sent {
            Ok(answer) => {
                if let Some(voice) = &voice {
                    voice.posted(app, &answer);
                }
                let mut body = json!(answer);
                body["opening"] = result["opening"].clone();
                Json(body).into_response()
            }
            Err(why) => why.into_response(),
        };
    }
    // The caller, and those of the call who can take speech, for a message that carries one.
    let mut in_call: Option<(&str, Vec<String>)> = None;
    // A message that says nothing is refused before its call is asked.
    if !call_id.is_empty() && !python::strip(&request.text).is_empty() {
        let caller = match principal {
            Principal::Device { device_id, .. } => device_id.as_str(),
            Principal::Administrator => clarp_kernel::calls::ADMINISTRATOR,
            Principal::Tools => {
                eprintln!("clarp-host: agent token routing call {call_id:?}");
                clarp_kernel::calls::ADMINISTRATOR
            }
        };
        let named = match python::strip(&request.session) {
            "" => addressed::DEFAULT_SESSION,
            named => named,
        };
        let desk = app.calls.clone();
        match desk.route(app, (caller, &call_id, named)).await {
            Ok(Ok((session, reachable))) => {
                request.session = session;
                in_call = Some((caller, reachable));
            }
            Ok(Err(refused)) => {
                let status = StatusCode::from_u16(refused.status).unwrap_or(StatusCode::CONFLICT);
                return (status, Json(refused.body)).into_response();
            }
            Err(unavailable) => return ApiError::from(unavailable).into_response(),
        }
    }
    let spoken_in_call = in_call.is_some()
        && (request.input_kind.as_deref() == Some("voice")
            || [
                request.utterance_id.as_deref(),
                request.transcription_id.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(|id| !python::strip(id).is_empty()));
    let call_sender = spoken_in_call.then(|| crate::coordination::Made {
        voice_call: Some(call_id.clone()),
        ..made.clone()
    });
    let made = call_sender.as_ref().unwrap_or(made);
    // What was dictated hands-free and is not said to be for the agent it names is shown
    // to the router of spoken messages first, when there is one: it may give the message
    // to another agent, ask its user whom it was for, or do what was asked for in it.
    let dictated = request.hands_free == Some(true) && request.force_session != Some(true);
    if dictated && !python::strip(&request.text).is_empty() {
        let trace = match request.trace_id.as_deref().map(python::strip) {
            Some(named) if !named.is_empty() => named.to_string(),
            _ => ids::hex(8),
        };
        request.trace_id = Some(trace.clone());
        let asked = match python::strip(&request.session) {
            "" => addressed::DEFAULT_SESSION.to_string(),
            asked => asked.to_string(),
        };
        // In a call, nobody but those of the call who can take speech can be meant.
        let only = in_call.as_ref().map(|(_, reachable)| reachable.as_slice());
        match crate::router::route(
            app,
            &request,
            &trace,
            &asked,
            only,
            made,
            recipient.as_deref_mut(),
        )
        .await
        {
            Ok(crate::router::Routed::NotMine) => {}
            Ok(crate::router::Routed::Answered(status, answer)) => {
                if let (Some((caller, _)), true) = (&in_call, answer.ok) {
                    // Another agent of the call got it: the floor is that agent's.
                    if !answer.session.is_empty() && answer.session != asked {
                        let desk = app.calls.clone();
                        let to = (*caller, call_id.as_str(), answer.session.as_str());
                        let _ = desk.routed(app, to).await;
                    }
                }
                if let Some(voice) = &voice {
                    voice.posted(app, &answer);
                }
                return (status, Json(answer)).into_response();
            }
            Err(refused) => return refused.into_response(),
        }
    }
    match send_as(app, request, false, None, made, recipient).await {
        Ok(sent) => {
            if let Some(voice) = &voice {
                voice.posted(app, &sent);
            }
            Json(sent).into_response()
        }
        Err(refused) => refused.into_response(),
    }
}

/// Takes a message for an agent: what `POST /send` does, and what an agent's own tool does
/// when it writes to another agent.
pub(crate) async fn send_message(
    app: &App,
    request: SendRequest,
) -> Result<SendResponse, ApiError> {
    send_as(
        app,
        request,
        false,
        None,
        &crate::coordination::Made::default(),
        None,
    )
    .await
}

/// Takes a message for an agent from whoever made it: the turn of an agent's own tool that
/// sends it, as `clarp-admin prompt` does.
pub(crate) async fn send_from(
    app: &App,
    request: SendRequest,
    made: &crate::coordination::Made,
) -> Result<SendResponse, ApiError> {
    send_as(app, request, false, None, made, None).await
}

/// Takes a message the Host sends by itself: a heartbeat, a prompt at a set time, the task
/// of a fork. It is a message like any other, but for this: no app gave it an id, and the
/// apps are told of it under none.
pub(crate) async fn send_own(app: &App, request: SendRequest) -> Result<SendResponse, ApiError> {
    send_as(
        app,
        request,
        true,
        None,
        &crate::coordination::Made::default(),
        None,
    )
    .await
}

/// A message of the user's sent again at their word (`POST /turn-retry`): the user's send,
/// from nobody's turn.
pub(crate) async fn send_again(app: &App, request: SendRequest) -> Result<SendResponse, ApiError> {
    send_as(
        app,
        request,
        false,
        None,
        &crate::coordination::Made::default(),
        None,
    )
    .await
}

/// Delivers a due schedule, keeping the prompt and reply in Session view.
pub(crate) async fn send_scheduled_prompt(
    app: &App,
    request: SendRequest,
) -> Result<SendResponse, ApiError> {
    let made = crate::coordination::Made {
        housekeeping: true,
        ..Default::default()
    };
    send_as(app, request, true, None, &made, None).await
}

/// Hands a turn to an agent for Oracle delegation, allowing dispatch to the anonymous internal
/// Oracle primary agent (`oracle-internal`) when `request.session` names it.
pub(crate) async fn send_oracle_message(
    app: &App,
    request: SendRequest,
) -> Result<SendResponse, ApiError> {
    send_as_with(
        app,
        request,
        false,
        None,
        &crate::coordination::Made::default(),
        None,
        true,
    )
    .await
}

async fn send_as(
    app: &App,
    request: SendRequest,
    own: bool,
    binding: Option<(&str, &str, u64)>,
    made: &crate::coordination::Made,
    recipient: Option<&mut String>,
) -> Result<SendResponse, ApiError> {
    send_as_with(app, request, own, binding, made, recipient, false).await
}

async fn send_as_with(
    app: &App,
    request: SendRequest,
    own: bool,
    binding: Option<(&str, &str, u64)>,
    made: &crate::coordination::Made,
    recipient: Option<&mut String>,
    allow_oracle_internal: bool,
) -> Result<SendResponse, ApiError> {
    // What the Python Host refuses a send with, in its order and its words (plain text).
    let text = python::strip(&request.text).to_string();
    if text.is_empty() {
        return Err(ApiError::plain(StatusCode::BAD_REQUEST, "empty text"));
    }
    // What the owner's send does while the agent works (feature `send_while_busy`); only the
    // owner's own send said to the agent acts on it, which the agent's thread decides.
    let while_busy = match request.while_busy.as_deref().map(python::strip) {
        None => crate::agent::Busy::Unasked,
        Some(word) => match clarp_kernel::while_busy::WhileBusy::named(word) {
            Some(asked) => crate::agent::Busy::Asked(asked),
            None => {
                return Err(ApiError::plain(
                    StatusCode::BAD_REQUEST,
                    clarp_kernel::while_busy::NOT_A_VALUE,
                ));
            }
        },
    };
    // The trace it travels under: the one it names, or one of the Host's.
    let trace_id = match request.trace_id.as_deref().map(python::strip) {
        Some(named) if !named.is_empty() => named.to_string(),
        _ => ids::hex(8),
    };
    // Whom it is for. What was typed, or dictated for the agent that is open, is for the
    // agent it names. What was dictated hands-free is for the agent whose name it begins
    // with, and without a name it stays with the agent that is open (`addressed`).
    let asked = match python::strip(&request.session) {
        "" => addressed::DEFAULT_SESSION,
        asked => asked,
    };
    let forced = request.force_session == Some(true) || request.hands_free != Some(true);
    let (member, text, chosen) = if forced {
        let found = app.member(asked).or_else(|| {
            allow_oracle_internal
                .then(|| app.oracle_internal_named(asked))
                .flatten()
        });
        let Some(member) = found else {
            return Err(ApiError::plain(
                StatusCode::NOT_FOUND,
                "unknown forced agent",
            ));
        };
        (member, text, true)
    } else if request.orchestrator_fallback == Some(true) {
        // The app could not tell whom it is for and asks the router of spoken messages. This
        // Host has none: the answer of a Python Host whose router is off, which is how it
        // comes. Nothing is sent, and the app asks its user.
        return Ok(SendResponse {
            ok: true,
            trace_id,
            orchestrator: Some(
                json!({ "action": "disabled", "decision_id": null, "decision": null }),
            ),
            ..SendResponse::default()
        });
    } else {
        let directory = app.fleet.directory();
        let agents: Vec<(&str, &str)> = directory
            .members
            .iter()
            .map(|member| {
                (
                    member.record.session.as_str(),
                    member.record.persona.as_str(),
                )
            })
            .collect();
        let open = directory
            .focus
            .as_deref()
            .and_then(|open| directory.by_id(open))
            .map_or("", |member| member.record.session.as_str());
        let target = addressed::target(&text, (asked, open, addressed::DEFAULT_SESSION), &agents);
        let Some(member) = directory.by_session(&target.session).cloned() else {
            return Err(ApiError::plain(StatusCode::NOT_FOUND, "unknown agent"));
        };
        (member, target.text, target.by_name)
    };
    if let Some(recipient) = recipient {
        recipient.clone_from(&member.record.agent_id);
    }
    member.agent.accepting_work()?;
    member.agent.require_here()?;
    // A tool that takes its message on its command line takes no more than fits there:
    // refused before anything is kept, in the Python Host's words.
    let tool = clarp_backend::by_id(&member.record.backend);
    if let Some(most) = tool.and_then(|tool| tool.message_most())
        && text.len() > most
    {
        let why = format!(
            "This message is {} KiB, more than the {} KiB this agent can take in one \
             message. Shorten it or split it into several messages.",
            text.len() / 1024,
            most / 1024
        );
        return Err(ApiError::plain(StatusCode::PAYLOAD_TOO_LARGE, why));
    }
    // Who it comes from. A sender named in the body is a claim. It supplies the message's
    // sender, while a user or Oracle origin still governs the coordination audience (PR 482).
    // Without a sender, use the origin the client names if it is allowed, or the user.
    // Only the Host can stamp an origin such as a janitor or a leader's tick.
    //
    // Who made it decides too (the Python Host's `SendRequest.from_payload`, its PR 482): a
    // send made from another agent's own turn (the token it presents) is that agent's, its
    // sender where it names none, and never the user's word; a turn of one agent may not name
    // another as its sender; a peer Host forwards only its agents' messages; and an agent
    // waking itself from its own turn is automation.
    let (caller, caller_session) = made.turn.clone().unwrap_or_default();
    let known_sender = sender_known(app, request.sender.as_ref());
    let provided = sender_named(request.sender.as_ref())
        .map(python::strip)
        .filter(|name| !name.is_empty());
    let foreign = made.internal_sender.or_else(|| {
        provided.filter(|_| {
            made.owner_token && made.turn.is_none() && !made.peer && known_sender.is_empty()
        })
    });
    let principal_sender = if made.internal_sender.is_some() {
        ""
    } else {
        &known_sender
    };
    let mut principal = coordination::principal(
        &member.record.agent_id,
        principal_sender,
        &caller,
        caller_session.as_deref(),
    )
    .map_err(crate::coordination::refused)?;
    let mut claimed = request.sender.as_ref();
    if caller_session.is_some() && known_sender.is_empty() && provided.is_some() {
        // A foreign label cannot stand in for a local agent with a verified turn.
        claimed = None;
        principal.sender_agent_id.clone_from(&caller);
    }
    let sender = if let Some(name) = foreign {
        Some(Sender {
            agent_id: String::new(),
            name: name.to_owned(),
            session: name.to_owned(),
        })
    } else {
        sender(app, claimed).or_else(|| {
            (!principal.sender_agent_id.is_empty())
                .then(|| sender_by_id(app, &principal.sender_agent_id))
                .flatten()
        })
    };
    // From an agent bound to a model provider of its own, to an agent that may not read it:
    // that a message came, and not what it says (`bound_privacy`).
    let withheld = sender
        .as_ref()
        .filter(|sender| !sender.agent_id.is_empty())
        .and_then(|sender| {
            let directory = app.fleet.directory();
            let from = directory.by_id(&sender.agent_id)?;
            crate::bound_privacy::withheld_message(&from.record, &member.record)
        });
    let words_withheld = withheld.is_some();
    let text = withheld.unwrap_or(text);
    if let Some(sender) = &sender
        && app
            .fleet
            .delegation_view
            .has_principal(&member.record.agent_id)
    {
        let delegation = app
            .fleet
            .goal_delegation(crate::fleet::delegations::Request::Current(
                member.record.agent_id.clone(),
            ))
            .await?;
        if delegation["delegate_agent_id"].as_str() == Some(sender.agent_id.as_str()) {
            return Err(ApiError::plain(
                StatusCode::FORBIDDEN,
                "a bookkeeping delegate does not message its principal",
            ));
        }
    }
    let from_agent = || Origin::Agent {
        agent_id: sender
            .as_ref()
            .map(|sender| sender.agent_id.clone())
            .unwrap_or_default(),
    };
    use clarp_kernel::teams::runtime::{self as team, LEADER_TICK};
    let named = if own && request.origin.as_deref() == Some(LEADER_TICK) {
        if !app
            .teams
            .read(|teams, _| team::nudge_allowed(teams, &member.record.agent_id))
        {
            return Err(ApiError::plain(StatusCode::CONFLICT, team::NUDGE_DISABLED));
        }
        LEADER_TICK.to_owned()
    } else if foreign.is_some() {
        "agent".to_owned()
    } else {
        coordination::origin(request.origin.as_deref(), &principal, made.peer)
    };
    // The local prompt tool and scheduler mark their housekeeping before it gets here.
    // A shared origin name or sender identity alone does not identify a reminder.
    let coordination = (coordination::is_coordination(
        &member.record.agent_id,
        Some(&named),
        Some(&principal.sender_agent_id),
    ) || made.housekeeping)
        .then(|| principal.sender_agent_id.clone());
    if named == "heartbeat" && app.config.heartbeats_disabled {
        // A Host whose heartbeats are off takes none from outside either: the Python Host's
        // words for it.
        return Err(ApiError::plain(
            StatusCode::CONFLICT,
            "Heartbeats are disabled on this Host",
        ));
    }
    let origin = match (sender.is_some(), named.as_str()) {
        (true, _) | (false, "agent") => from_agent(),
        (false, "oracle" | "schedule" | "automation" | "watcher" | "heartbeat" | LEADER_TICK) => {
            Origin::Trigger {
                name: named.clone(),
            }
        }
        (false, _) => Origin::User,
    };
    // A person's words in a call are speech, answered aloud unless the app says otherwise:
    // its greeting, and what it sends with the call's id.
    let in_a_call = binding.is_some()
        || request
            .call_id
            .as_deref()
            .is_some_and(|call| !python::strip(call).is_empty());
    let spoken_unasked = in_a_call && origin == Origin::User;
    // Only a person moves the focus: the user, and the Oracle acting on what the user said
    // (the Python Host's `origins.FOCUS_ORIGINS`).
    let by_a_person = origin.is_user_send();
    // A message to an agent that is busy waits its turn, as on the Python Host, in the queue,
    // and enters the conversation when its turn starts, whoever sent it (issue 491). What
    // differs is what is told of it. A plain message was said: it keeps its delivery receipt
    // while it waits. One sent with `queue_if_busy` was left for later: it goes through the
    // queue even when nothing is in its way, and when it does not come from a person, a Stop
    // holds it. A person's plain message never waits behind a turn that is not a person's:
    // the agent steers it into that turn where its tool takes it now, else admits it direct
    // and that turn makes way (issue 839, `Agent::owner_goes_first`, `Actor::can_steer`).
    // A message from another agent of this Host never takes a running turn's place either:
    // it waits behind it like one left for later, and a Stop that came before does not hold
    // it (the Python Host's rule for a peer's message; one that asks to wait keeps its own).
    let from_peer =
        foreign.is_some() || matches!(&origin, Origin::Agent { agent_id } if !agent_id.is_empty());
    let admission = match (request.queue_if_busy.unwrap_or(false), by_a_person) {
        (false, _) if from_peer => Admission::Later,
        (false, _) => Admission::Queue,
        (true, true) => Admission::Later,
        (true, false) => Admission::Background,
    };
    // The id the app minted for it; where it minted none, its trace is its id, as on the
    // Python Host. It is filed under that id as it is where the id has the mark of a
    // message, as the phone's ids have, and with the mark before it otherwise.
    let minted = request.client_msg_id.as_deref().map(python::strip);
    let minted = minted.filter(|minted| !minted.is_empty());
    let (id, marked) = Message::filed(minted.unwrap_or(&trace_id));
    // The app names the sessions whose agents said something its user has not heard (the
    // first 64 names of a list; anything else names none).
    let unheard = match &request.unheard_audio_sessions {
        Some(Value::Array(sessions)) => {
            let named = sessions.iter().take(64).filter_map(Value::as_str);
            named
                .map(python::strip)
                .any(|session| session == member.record.session)
        }
        _ => false,
    };
    // Answered aloud only when the app asks for it: it does when its user has voice on. A send
    // that says nothing is answered in text, whoever sent it, but for a person's words in a
    // call. And never where nothing on this Host could speak the agent: such a turn is not
    // framed as spoken, and its reply is not reported as not spoken (issue 802); the agent's
    // profile says once that speech is not set up.
    let wants_speak = request.synthesize_audio.unwrap_or(spoken_unasked);
    let (speak, call_header, (), user_word) = tokio::join!(
        async { wants_speak && app.mouth.can_speak(&member.record).await },
        app.calls.header(app, &member.record.session),
        async {
            if by_a_person && !member.record.is_oracle_internal {
                // The herald follows the owner's attention. A message from an agent or an
                // automation cannot move it away from the chat or call the owner is using.
                app.mouth.sent(&member.record.session).await;
            }
        },
        crate::coordination::front_desk_word(app, made),
    );
    let text_chat =
        made.text_chat && origin == Origin::User && coordination.is_none() && !in_a_call && !own;
    let voice_call = made.voice_call.clone().filter(|call| {
        by_a_person
            && coordination.is_none()
            && binding.is_none()
            && request.call_id.as_deref().map(python::strip) == Some(call.as_str())
    });
    let message = Message {
        managed_model: None,
        sent_at_ms: None,
        id,
        marked,
        unminted: own,
        text,
        origin,
        trace_id: Some(trace_id.clone()),
        sender,
        client: request.client.as_deref().and_then(client_name),
        speak,
        text_chat,
        unheard,
        // An agent the user spoke to in a call, not long ago, is told who else is in the
        // call and what was said since it last spoke.
        call: Some(call_header).filter(|header| !header.is_empty()),
        voice_call,
        intention: None,
    };
    let writer = match &message.origin {
        Origin::Agent { agent_id } if !agent_id.is_empty() => Some(agent_id.clone()),
        _ => None,
    };
    let guard = if binding.is_some() {
        Some(app.mouth.binding_admission.write().await)
    } else {
        None
    };
    let proof = binding
        .map(|(ring, _, epoch)| json!({"ring_id":ring,"kind":"greeting_reply","epoch":epoch}));
    // A plain send of the owner's in a chat, to an agent that is still being opened, is kept on
    // disk and answered at once; the agent takes it when it is open (issue 935).
    let plain = binding.is_none()
        && !in_a_call
        && !own
        && message.origin == Origin::User
        && coordination.is_none()
        && made.turn.is_none()
        && !made.peer
        && !made.housekeeping
        && !user_word;
    if plain
        && guard.is_none()
        && member.agent.view().broken.as_deref() == Some(crate::agent::OPENING)
    {
        let accepted = crate::accepted::Accepted {
            agent_id: member.record.agent_id.clone(),
            message: message.clone(),
            admission,
            while_busy: request
                .while_busy
                .as_deref()
                .map(|word| python::strip(word).to_string()),
            trace_named: made.trace_named,
            at_ms: app.clock.now_ms(),
        };
        let early = match member.agent.keep_while_opening(accepted).await.transpose() {
            Ok(Some(crate::agent::Early::Unkept(why))) => {
                eprintln!(
                    "clarp-host: send {} for agent {} goes to its mailbox: {why}",
                    crate::accepted::mark(&message.id),
                    member.record.session
                );
                None
            }
            Ok(early) => early,
            Err(why) => return Err(why.into()),
        };
        if let Some(early) = early {
            let kept = match early {
                crate::agent::Early::TraceTaken => {
                    return Err(ApiError::new(
                        StatusCode::CONFLICT,
                        clarp_actor::TRACE_TAKEN,
                    ));
                }
                crate::agent::Early::Had => None,
                crate::agent::Early::Unkept(_) => None,
                crate::agent::Early::Kept(kept) => Some(*kept),
            };
            let at = crate::accepted::mark(&message.id);
            match &kept {
                Some(early) => eprintln!(
                    "clarp-host: send {at} kept for agent {} while it is opened ({} ahead, again {}, \
                     queued {})",
                    member.record.session, early.kept.ahead, early.kept.again, early.queued
                ),
                None => eprintln!(
                    "clarp-host: send {at} for agent {} while it is opened: its log has it",
                    member.record.session
                ),
            }
            // The focus is the fleet's to keep: written beside the answer, never before it.
            if by_a_person && chosen {
                let (app, session) = (app.clone(), member.record.session.clone());
                tokio::spawn(async move {
                    if let Err(why) = app.fleet.open(session).await {
                        app.fleet.unkept("focus", &why.0);
                    }
                });
            }
            // One the log had already stands where it stands: nothing is told of it.
            let Some(early) = kept else {
                return Ok(SendResponse {
                    ok: true,
                    session: member.record.session.clone(),
                    dispatch: member.record.backend.clone(),
                    trace_id,
                    queued: Some(false),
                    queue_depth: Some(0),
                    queue_revision: Some(0),
                    ..SendResponse::default()
                });
            };
            // Where it stands and what is told of it, as the glance it was checked against has
            // the agent (never a view read after it), told while the agent's route is still
            // held: the agent takes nothing kept before this word is out, so its own word of
            // the send (its start, its row) comes after this one.
            let crate::agent::KeptEarly {
                kept,
                status,
                queued,
                route,
            } = early;
            let depth = status.listed_queue_depth + kept.ahead + 1;
            if !kept.again {
                let now = app.clock.now_ms();
                if queued {
                    // It waits: those who watch see it join the queue, as a waiting send does.
                    let mut told = wire::queue_joined(
                        &member.record,
                        &status,
                        wire::QueueIdentity {
                            client_id: message.told_id(),
                            origin: &message.origin,
                            sender_agent_id: None,
                            sender_name: None,
                        },
                        false,
                    );
                    told["queue_depth"] = json!(depth);
                    app.hub.publish(told, now);
                } else {
                    // Its row is the newest of the conversation now (`with_kept`).
                    let mut told = wire::transcript_updated(&member.record, &status);
                    told["head_revision"] = json!(status.head_revision + 1);
                    app.hub.publish(told, now);
                }
            }
            drop(route);
            return Ok(SendResponse {
                ok: true,
                session: member.record.session.clone(),
                dispatch: member.record.backend.clone(),
                trace_id,
                queued: Some(queued),
                queue_depth: Some(if queued { depth as u64 } else { 0 }),
                queue_revision: Some(if queued { status.queue_revision } else { 0 }),
                ..SendResponse::default()
            });
        }
    }
    let marks = clarp_actor::Marks {
        coordination,
        trace_named: made.trace_named,
        user_word,
        wait_for_turn: false,
    };
    let sent = match member
        .agent
        .send_while_busy(message, admission, proof, marks, while_busy)
        .await
    {
        Ok(Ok(sent)) => sent,
        // A trace another message of the agent has: no caller attaches its words, and the
        // mark with them, to that message's turn.
        Ok(Err(clarp_actor::TraceTaken)) => {
            drop(guard);
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                clarp_actor::TRACE_TAKEN,
            ));
        }
        Err(why) => {
            drop(guard);
            return Err(why.into());
        }
    };
    if let (Some((ring, id, epoch)), Some(turn)) = (binding, sent.turn) {
        app.calls
            .bind_clip(
                app,
                ring,
                &member.record.agent_id,
                clarp_kernel::rings::binding::Binding {
                    turn_id: turn.0,
                    kind: clarp_kernel::rings::binding::Kind::GreetingReply,
                    admission_id: id.into(),
                    epoch,
                },
            )
            .await?;
    }
    if sent.duplicate
        && let Some((ring, id, _)) = binding
    {
        app.calls
            .recover_clip(
                app,
                &member,
                ring,
                clarp_kernel::rings::binding::Kind::GreetingReply,
                id,
            )
            .await?;
    }
    drop(guard);
    if let Some(writer) = writer {
        // A helper that writes to the agent that made it has reported, and one that is
        // written to by it has more work.
        app.fleet
            .noted(writer, member.record.agent_id.clone())
            .await?;
    }
    if by_a_person
        && chosen
        && !member.record.is_oracle_internal
        && app.fleet.directory().focus.as_deref() != Some(member.record.agent_id.as_str())
    {
        // Writing to an agent makes it the open one, without a word about it: an agent a
        // message names, by its session or at its beginning. A message that only stayed
        // with the agent that was open opens nothing; skip the fleet actor hop when already open.
        if let Err(why) = app.fleet.open(member.record.session.clone()).await {
            app.fleet.unkept("focus", &why.0);
        }
    }
    Ok(SendResponse {
        ok: true,
        session: member.record.session.clone(),
        dispatch: member.record.backend.clone(),
        trace_id,
        queued: Some(sent.queued),
        // Where the queue stands with this message in it. A message that did not have to
        // wait says nothing about the queue: the Python Host answers zeros, and so does this.
        queue_depth: Some(if sent.queued {
            sent.queue.listed as u64
        } else {
            0
        }),
        queue_revision: Some(if sent.queued { sent.queue.revision } else { 0 }),
        words_withheld: words_withheld.then_some(true),
        while_busy: sent.while_busy.map(|done| done.done.name().to_owned()),
        fallback: sent.while_busy.and_then(|done| {
            let (from, reason) = done.fallback?;
            Some(clarp_protocol::responses::WhileBusyFallback {
                from: from.name().to_owned(),
                to: done.done.name().to_owned(),
                reason: reason.name().to_owned(),
                text: done.text()?.to_owned(),
            })
        }),
        ..SendResponse::default()
    })
}

async fn stop(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Json(request): Json<StopRequest>,
) -> Result<Json<StopResponse>, ApiError> {
    let by = crate::controls::control_of(
        &app,
        (&principal).into(),
        turn_of(&headers),
        request.actor.as_ref(),
        request.reason.as_ref(),
    )
    .await?;
    let main = request.target.as_deref().map(str::trim) == Some("main");
    Ok(Json(
        crate::controls::stop(&app, &request.session, by, main).await?,
    ))
}

/// The token of the turn a request says it comes from (`X-Clarp-Turn`), where it says so. A
/// header that is no text is a token of nobody.
pub(crate) fn turn_of(headers: &HeaderMap) -> Option<&str> {
    let token = headers.get(crate::turn_identity::HEADER);
    token.map(|token| token.to_str().unwrap_or_default())
}

/// `POST /repair-slot {session, reason, actor?}` (`controls::repair`).
async fn repair_slot(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let Ok(Value::Object(data)) = serde_json::from_slice::<Value>(&body) else {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "bad json"));
    };
    let repaired =
        crate::controls::repair(&app, &data, (&principal).into(), turn_of(&headers)).await?;
    Ok(Json(repaired))
}

async fn select(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    body: axum::body::Bytes,
) -> Result<Json<SelectResponse>, ApiError> {
    let data = crate::personas::object(&body)?;
    let session = body_text(&data, "session")?;
    if session.is_empty()
        || !session
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "bad session name"));
    }
    match app.fleet.select(session.to_owned()).await? {
        Some(record) => {
            // The chat this client opened, for what it records next.
            opened_by(&app, &principal, session).await;
            // The user turned to this agent: what the herald held of it is played.
            app.mouth.opened(&record.session).await;
            Ok(Json(SelectResponse {
                ok: true,
                session: record.session,
            }))
        }
        None => Err(ApiError::new(StatusCode::NOT_FOUND, "no such session")),
    }
}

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

/// Every job the Host knows that is worth showing, with the agent it belongs to.
async fn shown_jobs(
    app: &App,
    now: i64,
) -> Result<Vec<(Option<Arc<Member>>, Job, bool)>, ApiError> {
    let directory = app.fleet.directory();
    let mut jobs: Vec<(Option<Arc<Member>>, Job, bool)> = Vec::new();
    for member in &directory.members {
        let view = member.agent.view();
        if view.jobs.is_empty() {
            continue;
        }
        for job in &view.jobs {
            jobs.push((
                Some(member.clone()),
                job.clone(),
                view.mirrored_provider(&job.id),
            ));
        }
    }
    jobs.extend(
        app.fleet
            .computer_jobs()
            .await?
            .into_iter()
            .filter(|job| {
                job.status.is_active() || job.updated_at_ms >= now - crate::agent::JOB_SHOWN_FOR_MS
            })
            .map(|job| (None, job, false)),
    );
    // What runs first, then what ended; within each, the last changed first.
    jobs.sort_by_key(|(_, job, _)| {
        (
            job.status.is_terminal(),
            std::cmp::Reverse(job.updated_at_ms),
        )
    });
    Ok(jobs)
}

#[derive(Debug, Default, Deserialize)]
struct BackgroundJobsQuery {
    after_revision: Option<u64>,
}

/// `GET /background-jobs`: what runs, and what ended within a day.
async fn background_jobs(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<BackgroundJobsQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let now = app.clock.now_ms();
    let owner_reader = is_owner_reader(&principal, &headers);
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let revision = app.revisions.latest();
    let directory = app.fleet.directory();
    if owner_reader && query.after_revision.is_none() {
        let hit = {
            let entries = app
                .snapshot_cache
                .background_jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries
                .iter()
                .find(|entry| {
                    entry.limited == limited
                        && entry.snapshot_revision == revision
                        && weak_arc_eq(&entry.directory, &directory)
                        && now >= entry.cached_at_ms
                        && now - entry.cached_at_ms < entry.ttl_ms
                })
                .map(|entry| (entry.etag.clone(), entry.exact_digest, entry.body.clone()))
        };
        if let Some((etag, exact_digest, body)) = hit {
            if if_none_match_hits(&headers, &etag) {
                return Ok(crate::tagged::not_modified(&etag));
            }
            return Ok(cached_snapshot_response(&etag, exact_digest, body));
        }
    }
    let jobs = shown_jobs(&app, now).await?;
    let (active, ended): (Vec<_>, Vec<_>) =
        jobs.iter().partition(|(_, job, _)| job.status.is_active());
    let has_active = !active.is_empty();
    let ttl_ms = if has_active {
        BG_JOBS_TTL_ACTIVE_MS
    } else {
        let mut ttl = BG_JOBS_TTL_QUIET_MS;
        for (_, job, _) in &ended {
            let expires_at = job
                .updated_at_ms
                .saturating_add(crate::agent::JOB_SHOWN_FOR_MS);
            ttl = ttl.min(expires_at.saturating_sub(now).max(0));
            if ttl == 0 {
                break;
            }
        }
        ttl
    };
    let listed: Vec<Value> = active
        .iter()
        .chain(ended.iter().take(100))
        .filter(|(_, _, hidden)| !hidden)
        .map(|(member, job, _)| project_job(member.as_deref(), &app.server_id, job, now))
        .collect();
    let after_revision = app.revisions.latest();
    let delta_key = format!("jobs:{limited}");
    let digests: Vec<(String, [u8; 32])> = listed
        .iter()
        .map(|row| {
            let id = row["id"].as_str().unwrap_or_default().to_owned();
            (id, crate::delta::digest_job_value(row))
        })
        .collect();
    let digest_refs: Vec<(&str, [u8; 32])> = digests
        .iter()
        .map(|(id, d)| (id.as_str(), *d))
        .collect();
    if let Some(after_rev) = query.after_revision {
        let outcome = app
            .snapshot_cache
            .jobs_delta
            .diff(&delta_key, &digest_refs, after_rev);
        let body = match outcome {
            crate::delta::DeltaOutcome::Delta {
                revision: delta_rev,
                changed,
                removed,
            } => {
                let changed_jobs: Vec<&Value> = changed.into_iter().map(|i| &listed[i]).collect();
                json!({
                    "jobs": changed_jobs,
                    "removed": removed,
                    "revision": delta_rev,
                    "delta": true,
                    "full": false,
                    "snapshot_revision": after_revision,
                    "observed_at": now,
                })
            }
            crate::delta::DeltaOutcome::Full {
                revision: delta_rev,
            } => json!({
                "jobs": listed,
                "removed": [],
                "revision": delta_rev,
                "delta": false,
                "full": true,
                "snapshot_revision": after_revision,
                "observed_at": now,
            }),
        };
        return Ok(Json(body).into_response());
    }
    let delta_rev = app
        .snapshot_cache
        .jobs_delta
        .observe(&delta_key, &digest_refs);
    let body = json!({
        "jobs": listed,
        "revision": delta_rev,
        "snapshot_revision": after_revision,
        "observed_at": now,
    });
    if owner_reader && let Ok(serialized) = serde_json::to_vec(&body) {
        let caller = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Owner,
            limited,
        };
        let etag = tag_ignoring_json_fields(
            &caller,
            &serialized,
            &[
                b"\"observed_at\":",
                b"\"elapsed_ms\":",
                b"\"heartbeat_age_ms\":",
            ],
        );
        let exact_digest = crate::tagged::body_exact_digest(&serialized);
        let bytes = axum::body::Bytes::from(serialized);
        if ttl_ms > 0 && after_revision == revision {
            let mut entries = app
                .snapshot_cache
                .background_jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries.retain(|entry| entry.limited != limited);
            if entries.len() >= BG_JOBS_CACHE_MAX {
                entries.remove(0);
            }
            entries.push(CachedBackgroundJobs {
                limited,
                snapshot_revision: revision,
                directory: Arc::downgrade(&directory),
                etag: etag.clone(),
                exact_digest,
                body: bytes.clone(),
                cached_at_ms: now,
                ttl_ms,
            });
        }
        if if_none_match_hits(&headers, &etag) {
            return Ok(crate::tagged::not_modified(&etag));
        }
        return Ok(cached_snapshot_response(&etag, exact_digest, bytes));
    }
    Ok(Json(body).into_response())
}

fn project_job(member: Option<&Member>, computer_id: &str, job: &Job, now: i64) -> Value {
    match member {
        Some(member) => wire::job(&member.record, job, now),
        None => wire::computer_job(computer_id, job, now),
    }
}

/// The agent a job belongs to, with the job as it stands.
async fn job_and_owner(app: &App, job_id: &str) -> Result<Option<(Arc<Member>, Job)>, ApiError> {
    let Some(agent_id) = app.fleet.job_owner(job_id.to_string()).await? else {
        return Ok(None);
    };
    let directory = app.fleet.directory();
    let Some(member) = directory
        .named(&agent_id)
        .filter(|member| member.record.agent_id == agent_id)
    else {
        return Ok(None);
    };
    let job = member.agent.job_record(job_id.to_owned()).await?;
    Ok(job.map(|job| (member.clone(), job)))
}

/// `GET /background-jobs/<id>`: one job with its timeline, its progress and the end of its log.
async fn background_job(
    State(app): State<App>,
    Path(job_id): Path<String>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, ApiError> {
    let (member, job, timeline) = if let Some((member, job)) = job_and_owner(&app, &job_id).await? {
        let timeline = member.agent.job_timeline(job.id.clone(), 200).await?;
        (Some(member), job, timeline)
    } else if let Some(row) = app.fleet.computer_job(job_id).await? {
        (None, row.job, row.timeline)
    } else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "job not found"));
    };
    let now = app.clock.now_ms();
    let owner = member.as_ref().map(|m| &m.record);
    // A log may hold anything its worker printed: a device with limited scope is shown the
    // timeline and the progress, not the file.
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let log = if limited {
        joblog::forbidden()
    } else if job.provider_owned() {
        joblog::provider_output(&job.metadata)
    } else {
        let roots = joblog::roots(&job.worker_cwd, owner.map_or("", |r| &r.cwd));
        joblog::tail(&job.log_path, &roots, joblog::TAIL_BYTES)
    };
    Ok(Json(json!({
        "job": project_job(member.as_deref(), &app.server_id, &job, now),
        "handle": job.handle(),
        "is_process": true,
        "owner_session": owner.map_or("", |r| r.session.as_str()),
        "owner_agent_id": owner.map_or("", |r| r.agent_id.as_str()),
        "started_trace_id": job.started_trace_id,
        "helper_session": "",
        "progress": { "text": job.progress_text, "at": job.progress_at_ms },
        "timeline": wire::job_timeline(&timeline),
        "log": log,
    })))
}

#[derive(Debug, Deserialize)]
struct CancelQuery {
    expected_generation: Option<String>,
}

/// The largest generation a JSON client can hold exactly.
const MAX_GENERATION: u64 = (1 << 53) - 1;

/// The run a cancel names: in the address, or else in the body. `Err` for one that is no
/// run's number. Absent means "whatever run there is".
fn expected_generation(query: &CancelQuery, body: &[u8]) -> Result<Option<u64>, ()> {
    let in_range = |value: u64| (1..=MAX_GENERATION).contains(&value);
    if let Some(raw) = &query.expected_generation {
        let raw = raw.trim();
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(());
        }
        return raw
            .parse()
            .ok()
            .filter(|v| in_range(*v))
            .map(Some)
            .ok_or(());
    }
    if body.is_empty() {
        return Ok(None);
    }
    let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(body) else {
        return Err(());
    };
    match fields.get("expected_generation") {
        None => Ok(None),
        Some(value) => value.as_u64().filter(|v| in_range(*v)).map(Some).ok_or(()),
    }
}

/// `DELETE /background-jobs/<id>`: the user ends a job. With `expected_generation`, only if it
/// is still that run.
async fn cancel_background_job(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
    Query(query): Query<CancelQuery>,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let Ok(expected) = expected_generation(&query, &body) else {
        let refused = json!({ "ok": false, "error": "invalid expected_generation" });
        return Ok((StatusCode::BAD_REQUEST, Json(refused)).into_response());
    };
    let owned = job_and_owner(&app, &job_id).await?;
    let is_agent = principal == Principal::Tools;
    let caller_label = if is_agent {
        let caller = crate::turn_identity::presented(&app, turn_of(&headers)).await?;
        let reader = match &caller {
            Some(caller) => crate::bound_privacy::Reader::agent(&caller.record),
            None => crate::bound_privacy::Reader::Unknown,
        };
        if let Some((member, _)) = &owned
            && !crate::bound_privacy::may_read(&reader, &member.record)
        {
            return Err(crate::bound_privacy::words_refused(&member.record.persona));
        }
        let who = caller
            .as_ref()
            .map_or("unattributed", |c| c.record.session.as_str());
        eprintln!("clarp-host: agent ({who}) cancelling background job {job_id}");
        caller
            .as_ref()
            .map_or_else(|| "an agent".to_string(), |c| c.record.session.clone())
    } else {
        "the user".to_string()
    };
    if let Some((member, current)) = &owned
        && current.provider_owned()
    {
        let job = wire::job(&member.record, current, app.clock.now_ms());
        let (status, mut receipt) = clarp_kernel::provider_tasks::cancel_refusal(&job);
        if let Some(wanted) = expected.filter(|generation| *generation != current.generation) {
            receipt["error"] = json!("generation_mismatch");
            receipt["expected_generation"] = json!(wanted);
            receipt["current_generation"] = json!(current.generation);
        }
        return Ok((
            StatusCode::from_u16(status).unwrap_or(StatusCode::CONFLICT),
            Json(receipt),
        )
            .into_response());
    }
    let member = owned.map(|(m, _)| m);
    let command = JobCommand::Cancel {
        id: job_id.clone(),
        expected_generation: expected,
        reason: if is_agent {
            "agent_cancelled"
        } else {
            "user_cancelled"
        }
        .to_string(),
    };
    let change = match &member {
        Some(member) => member
            .agent
            .job(command)
            .await?
            .map_err(|refusal| ApiError::new(StatusCode::BAD_REQUEST, refusal.to_string()))?,
        None => {
            if app.fleet.computer_job(job_id).await?.is_none() {
                return Err(ApiError::new(StatusCode::NOT_FOUND, "job not found"));
            }
            app.ears.installs.cancel(&app, command).await?
        }
    };
    let Some(job) = change.job else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "job not found"));
    };
    let changed = change.record.is_some();
    let now = app.clock.now_ms();
    let mut receipt = json!({
        "changed": changed,
        "job": project_job(member.as_deref(), &app.server_id, &job, now),
        "job_handle": job.handle(),
    });
    let conflict = |receipt: &mut Value, error: String| {
        receipt["ok"] = json!(false);
        receipt["error"] = json!(error);
        (StatusCode::CONFLICT, Json(receipt.clone())).into_response()
    };
    if change.generation_mismatch {
        receipt["expected_generation"] = json!(expected);
        receipt["current_generation"] = json!(job.generation);
        return Ok(conflict(&mut receipt, "generation_mismatch".to_string()));
    }
    if job.status != clarp_kernel::jobs::JobStatus::Cancelled {
        let error = format!("job already {}", job.status.as_str());
        return Ok(conflict(&mut receipt, error));
    }
    if changed {
        app.snapshot_cache
            .background_jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
    if changed && let Some(member) = member {
        // The job is closed for its worker from this moment. The owner is told, so that it
        // can clean up what the worker left; nothing depends on that message arriving.
        let worker_pid = match job.worker.pid {
            0 => "unknown".to_string(),
            pid => pid.to_string(),
        };
        let token = match job.worker.start_token.as_str() {
            "" => "unknown",
            token => token,
        };
        let handle = job.handle();
        let text = format!(
            "{caller_label} cancelled background job {}: {} (handle {handle}; pid={worker_pid} \
             start_token={token}). Before stopping anything, run `clarp-agent-bg {} job-cancelled \
             {handle}`. Proceed only if it returns 0 and the target process still matches that \
             exact worker identity; otherwise this cleanup was superseded by a newer generation.",
            job.id, job.title, member.record.session
        );
        let message = Message {
            id: format!("u-{}", ids::uuid()),
            text,
            origin: Origin::Trigger {
                name: "automation".to_string(),
            },
            trace_id: Some(ids::hex(8)),
            sender: None,
            client: None,
            ..Message::default()
        };
        let _ = member.agent.send(message, Admission::Queue).await;
    }
    receipt["ok"] = json!(true);
    Ok(Json(receipt).into_response())
}

#[derive(Debug, Deserialize)]
struct SessionQuery {
    session: String,
}

/// What waits in an agent's mailbox.
async fn queue(
    State(app): State<App>,
    Query(query): Query<SessionQuery>,
) -> Result<Json<Value>, ApiError> {
    let member = app
        .anyone(&query.session)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "agent not found"))?;
    // An agent that is still being opened answers from its glance, with the sends kept for it
    // that will wait behind what waited already (issue 935): its queue as its sends will make it.
    // What was kept is read before the glance: a send taken meanwhile is in the agent's own
    // queue or log once its view is out, and a read that finds the view out asks the agent.
    // Read whole, as the store has it: a queue that is short of a kept send says it is gone.
    let kept = member
        .agent
        .kept_while_opening_read(&member.record.agent_id)
        .await;
    let (waiting, state) = match member.agent.queue_while_opening(kept).await {
        Some(read) => read?,
        None => member.agent.queue().await?,
    };
    let directory = app.fleet.directory();
    let items: Vec<Value> = waiting
        .iter()
        .filter(|item| !clarp_kernel::artifacts::forms::is_answer_delivery(&item.client_id))
        .map(|item| wire::queue_item(item, &directory))
        .collect();
    Ok(Json(json!({
        "items": items,
        "paused": state.paused,
        "revision": state.revision,
        // A message of the owner's sent now is read into the running turn (issue 867).
        "steerable": state.steerable,
    })))
}

/// `GET /live?session=`: everything that is shown of an agent's turn as it runs, for a client
/// that has just opened the chat or missed an event. Nothing explains a tool's use on this
/// Host, and the answer says so.
async fn shown(
    State(app): State<App>,
    Query(query): Query<ShownQuery>,
) -> Result<Json<Value>, ApiError> {
    let session = query.session.unwrap_or_default();
    let member = app
        .anyone(session.trim())
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "unknown session"))?;
    let mut whole = member.agent.shown().await?;
    let view = member.agent.view();
    let model = if member.record.model.is_empty() {
        view.status.answered_by.as_deref().unwrap_or("")
    } else {
        member.record.model.as_str()
    };
    if let Some(tokens) = view.status.context_tokens {
        whole["context_tokens"] = json!(tokens);
    }
    if let Some(window) = clarp_backend::context_window_for_model(&member.record.backend, model) {
        whole["context_window"] = json!(window);
    }
    let quota = crate::quota::rows(&app).await;
    if let Some(meter) = quota.account_quota(view.backend) {
        whole["account_quota"] = meter;
    }
    whole["tool_explanations"] = apps::explanations_told(&app);
    Ok(Json(whole))
}

#[derive(Debug, Deserialize)]
struct ShownQuery {
    session: Option<String>,
}

/// Lets a held mailbox run again.
async fn resume(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Json(request): Json<SessionRequest>,
) -> Result<Json<Value>, ApiError> {
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let member = app
        .member(&request.session)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "agent not found"))?;
    by.require_readable(&member.record)?;
    let (_, state) = member.agent.resume(by.actor).await?;
    Ok(Json(json!({
        "session": member.record.session,
        "count": state.listed,
        "paused": state.paused,
        "revision": state.revision,
    })))
}

/// The agent a waiting message waits for, and the message as it waits there: by the id its
/// app gave it, which is what the queue names it by.
async fn waiting_named(
    app: &App,
    id: &str,
    by: &crate::controls::MutationCaller,
) -> Result<Option<(Arc<Member>, clarp_actor::Waiting)>, ApiError> {
    let directory = app.fleet.directory();
    let mut named: Option<(Arc<Member>, clarp_actor::Waiting)> = None;
    for member in &directory.members {
        if !by.may_read(&member.record) || member.agent.view().status.waiting.is_empty() {
            continue;
        }
        let (waiting, _) = member.agent.queue().await?;
        if let Some(found) = waiting.iter().find(|message| message.client_id == id) {
            // An app's ids are each agent's own here: an id that waits at two agents names
            // neither, and nothing is done to either.
            if named.is_some() {
                return Err(ApiError::new(StatusCode::CONFLICT, AMBIGUOUS_WAITING));
            }
            named = Some((member.clone(), found.clone()));
        }
    }
    Ok(named)
}

/// Why a waiting message is not acted on by an id that more than one agent holds waiting.
const AMBIGUOUS_WAITING: &str = "queued message id names more than one agent";

fn not_waiting() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "queued message not found")
}

/// `DELETE /turn-queue/<id>`: its user takes a waiting message back, whether it was said or
/// left for later. It never runs, and it was never in the conversation: no row of it is left.
/// A hold that held nothing else is over.
async fn take_back(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let Some((member, waiting)) = waiting_named(&app, &id, &by).await? else {
        return Err(not_waiting());
    };
    // It may have gone to run since it was looked for.
    let (waited, _) = member.agent.withdraw(waiting.turn, by.actor).await?;
    if !waited {
        return Err(not_waiting());
    }
    Ok(Json(json!({ "ok": true })))
}

/// `PUT /turn-queue/<id>` with `{text}`: its user changes the words of a waiting message. Its
/// turn answers the new words, and its row, written when that turn starts, holds them: a
/// rewording either comes before the start or finds nothing waiting. Only a message that a
/// build before issue 491 put into the conversation while it waited is refused: what is in the
/// conversation was said, and stands.
async fn reword(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    // What is asked is read before what waits is looked for, as on the Python Host.
    let said: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let text = said["text"].as_str().map(python::strip).unwrap_or_default();
    if text.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "text required"));
    }
    let speak = audio_asked(&said)?;
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let Some((member, waiting)) = waiting_named(&app, &id, &by).await? else {
        return Err(not_waiting());
    };
    // A goal's wake is the Host's own: its queue item shows a check-in, not its words, and
    // saving that over the prompt would wake the agent with nothing to go on. Told by what
    // waits, not by the id alone: a person's message keeps its words whatever id it has.
    if wire::is_goal_wake(&waiting) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "a goal's check-in is the Host's own and cannot be edited",
        ));
    }
    // Not aloud where nothing on this Host could speak the agent (issue 802).
    let speak = match speak {
        Some(true) => Some(app.mouth.can_speak(&member.record).await),
        asked => asked,
    };
    match member
        .agent
        .reword(waiting.turn, text.to_string(), speak)
        .await?
    {
        Reworded::Done => Ok(Json(json!({ "ok": true }))),
        Reworded::NotWaiting => Err(not_waiting()),
        Reworded::InConversation => Err(ApiError::new(
            StatusCode::CONFLICT,
            "message is already in the conversation",
        )),
    }
}

/// `synthesize_audio` of a body that changes a waiting message: the app's audio setting now,
/// which replaces the message's own. Absent (or null), the message keeps its own.
fn audio_asked(said: &Value) -> Result<Option<bool>, ApiError> {
    match said.get("synthesize_audio") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(audio)) => Ok(Some(*audio)),
        Some(_) => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "synthesize_audio must be a boolean",
        )),
    }
}

/// `POST /turn-queue/<id>/send`: its user sends one waiting message now. It runs although
/// the queue is held, and what else waits stays held; while a turn runs nothing is sent
/// past it. Answered as a send that did not have to wait.
async fn send_by_hand(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    // The body may be empty: then the message keeps how it was to be answered. One that says
    // something says it in JSON.
    let said: Value = if body.iter().all(u8::is_ascii_whitespace) {
        Value::Null
    } else {
        serde_json::from_slice(&body)
            .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid JSON body"))?
    };
    let speak = audio_asked(&said)?;
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let Some((member, waiting)) = waiting_named(&app, &id, &by).await? else {
        return Err(not_waiting());
    };
    // Not aloud where nothing on this Host could speak the agent (issue 802).
    let speak = match speak {
        Some(true) => Some(app.mouth.can_speak(&member.record).await),
        asked => asked,
    };
    match member.agent.send_now(waiting.turn, by.actor, speak).await? {
        ByHand::Sent => {
            let answer = json!({
                "ok": true,
                "session": member.record.session,
                "queued": false,
                "queue_depth": 0,
                "queue_revision": 0,
            });
            Ok((StatusCode::ACCEPTED, Json(answer)).into_response())
        }
        ByHand::NotWaiting => Err(not_waiting()),
        ByHand::AtWork => Err(ApiError::new(
            StatusCode::CONFLICT,
            "agent is still working",
        )),
    }
}

/// A refusal of a waiting message's steer or take-over: a code an app acts on, and words.
fn queue_refusal(status: StatusCode, code: &str, words: &str) -> ApiError {
    ApiError::custom(status, words, json!({ "error": words, "code": code }))
}

/// What waits under an id no longer, or is being read into the running turn already.
fn not_waiting_coded() -> ApiError {
    queue_refusal(
        StatusCode::NOT_FOUND,
        "not_waiting",
        "queued message not found",
    )
}

/// Another sender's waiting message: only the owner's own is steered or takes over.
fn not_the_owners() -> ApiError {
    queue_refusal(
        StatusCode::CONFLICT,
        "not_the_owners",
        "only the owner's own message can be steered or take over a turn",
    )
}

/// `POST /turn-queue/<id>/steer`: its user has one waiting message of theirs read into the
/// running turn now (issue 867), as a send of it would be: the user's older waiting messages
/// go in first, oldest first. Its `/log` row then carries `read_into` with `at: steer`. Where
/// the turn cannot take it now (none runs, its tool takes no steered words, not yet or not
/// any more), it waits on, untouched.
async fn steer_waiting(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let Some((member, waiting)) = waiting_named(&app, &id, &by).await? else {
        return Err(not_waiting_coded());
    };
    match member.agent.steer(waiting.turn).await? {
        Steered::Done => {
            let answer = json!({
                "ok": true,
                "session": member.record.session,
                "queued": false,
            });
            Ok((StatusCode::ACCEPTED, Json(answer)).into_response())
        }
        Steered::NotWaiting => Err(not_waiting_coded()),
        Steered::NotTheOwners => Err(not_the_owners()),
        Steered::LeftForLater => Err(queue_refusal(
            StatusCode::CONFLICT,
            "left_for_later",
            "a message left for later waits for a turn of its own",
        )),
        Steered::NotSteerable => Err(queue_refusal(
            StatusCode::CONFLICT,
            "not_steerable",
            "the running turn cannot take a message now",
        )),
    }
}

/// `POST /turn-queue/<id>/take-over`: its user has one waiting message of theirs take over
/// the running turn (issue 867). That turn ends as stopped, for a newer message, and the
/// message runs next, at once, in the same conversation. The queue is not held, as a Stop
/// holds it; what else waits goes on after it. With no turn running there is nothing to take
/// over: the message is sent as any other. A message already being read into the turn cannot
/// take it over.
async fn take_over(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let Some((member, waiting)) = waiting_named(&app, &id, &by).await? else {
        return Err(not_waiting_coded());
    };
    match member.agent.take_over(waiting.turn, by.actor).await? {
        TakenOver::Done => {
            let answer = json!({
                "ok": true,
                "session": member.record.session,
                "taken_over": true,
            });
            Ok((StatusCode::ACCEPTED, Json(answer)).into_response())
        }
        TakenOver::NotWaiting => Err(not_waiting_coded()),
        TakenOver::NotTheOwners => Err(not_the_owners()),
        TakenOver::NoTurn => Err(queue_refusal(
            StatusCode::CONFLICT,
            "no_turn_running",
            "no turn runs: send the message instead",
        )),
        TakenOver::Uncuttable => Err(queue_refusal(
            StatusCode::CONFLICT,
            "turn_not_cuttable",
            "the running turn cannot be taken over; stop it instead",
        )),
    }
}

// ---- devices ---------------------------------------------------------------------------------

/// The public bootstrap response holds only the information an app compares before pairing.
async fn pairing_identity(State(app): State<App>, Extension(asker): Extension<Asker>) -> Response {
    if let Some(wait) = app.door.identity_refused(&asker.source) {
        return wait;
    }
    Json(json!({
        "server_id": app.server_id,
        "previous_server_ids": app.previous_server_ids,
        "name": app.config.name,
        "contract": { "host": HOST_CONTRACT },
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct ExchangeRequest {
    #[serde(default)]
    code: String,
    #[serde(default)]
    device_name: String,
}

/// A device hands in its code and is given a token of its own. Needs no token: the code is
/// the proof.
async fn pairing_exchange(
    State(app): State<App>,
    Extension(asker): Extension<Asker>,
    Json(request): Json<ExchangeRequest>,
) -> Result<Response, ApiError> {
    match app
        .fleet
        .exchange(request.code, request.device_name)
        .await?
    {
        Ok(device) => {
            let body = json!({ "device": device, "server": identity(&app) });
            Ok((StatusCode::CREATED, Json(body)).into_response())
        }
        // A code that is none is a failure to say who one is, and counted as one: codes
        // are not to be guessed at.
        Err(why) => match app.door.refused(&asker.source, "too many pairing failures") {
            Some(wait) => Ok(wait),
            None => Err(ApiError::new(StatusCode::CONFLICT, why)),
        },
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct IssueRequest {
    #[serde(default)]
    pub(crate) device_name: String,
    #[serde(default)]
    pub(crate) scope: String,
    pub(crate) ttl_seconds: Option<i64>,
    /// The address the device will reach this Host at. With it the answer carries the link
    /// that pairs a device when it is opened there.
    pub(crate) url: Option<String>,
    /// The device will reach this Host through its relay: the address is the relay's for
    /// this Host.
    #[serde(default)]
    pub(crate) relay: bool,
}

/// The administrator has a code made for a device.
async fn pairing_issue(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Json(request): Json<IssueRequest>,
) -> Result<Json<Value>, ApiError> {
    if principal == Principal::Tools {
        eprintln!("clarp-host: agent token requested POST /pairing/issue");
    }
    issue_pairing(&app, request).await.map(Json)
}

/// The same issuance used by the owner tool and the pairing endpoint.
pub(crate) async fn issue_pairing(app: &App, request: IssueRequest) -> Result<Value, ApiError> {
    let scope = Scope::parse(&request.scope)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "scope must be full or limited"))?;
    let through_the_relay = if request.relay {
        let none = "enable the managed relay before pairing through it";
        let relay = app.connector.pairing_url();
        Some(relay.ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, none))?)
    } else {
        None
    };
    let ttl = request.ttl_seconds.unwrap_or(pairing::DEFAULT_TTL_SECONDS);
    let issued = app
        .fleet
        .issue(request.device_name, scope, ttl)
        .await?
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    let mut answer = json!({
        "code": issued.code,
        "device_name": issued.device_name,
        "scope": issued.scope,
        "created_at": issued.created_at,
        "expires_at": issued.expires_at,
    });
    let url = through_the_relay.or(request.url);
    if let Some(url) = url.filter(|url| !url.trim().is_empty()) {
        let uri = format!(
            "clarp://pair?name={}&url={}&code={}",
            ids::in_a_link(&app.config.name),
            ids::in_a_link(url.trim()),
            ids::in_a_link(&issued.code)
        );
        answer["url"] = json!(url.trim());
        answer["uri"] = json!(uri);
    }
    Ok(answer)
}

async fn paired_devices(State(app): State<App>) -> Json<Value> {
    Json(public_devices(active_devices(&app)))
}

pub(crate) fn active_devices(app: &App) -> Vec<Device> {
    app.fleet
        .directory()
        .devices
        .values()
        .map(|device| device.public())
        .collect()
}

pub(crate) fn public_devices(mut devices: Vec<Device>) -> Value {
    devices.sort_by_key(|device| std::cmp::Reverse(device.created_at));
    json!({ "devices": devices })
}

#[derive(Debug, Deserialize)]
struct RevokeRequest {
    #[serde(default)]
    device_id: String,
}

async fn revoke_device(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Json(request): Json<RevokeRequest>,
) -> Result<Json<Value>, ApiError> {
    let limited_id = match &principal {
        Principal::Device {
            device_id,
            scope: Scope::Limited,
        } => Some(device_id.as_str()),
        Principal::Tools => {
            eprintln!(
                "clarp-host: agent token requested device revocation for {:?}",
                request.device_id
            );
            None
        }
        _ => None,
    };
    revoke_pairing(&app, &request.device_id, limited_id).await?;
    Ok(Json(json!({ "ok": true })))
}

pub(crate) async fn revoke_pairing(
    app: &App,
    requested: &str,
    limited_id: Option<&str>,
) -> Result<(), ApiError> {
    use clarp_kernel::devices::{self, RevokeRefusal};
    let device_id = devices::revoke_target(requested, limited_id)
        .map_err(|why| match why {
            RevokeRefusal::Missing => ApiError::new(StatusCode::BAD_REQUEST, "device_id required"),
            RevokeRefusal::OtherDevice => {
                ApiError::new(StatusCode::FORBIDDEN, devices::LIMITED_REFUSAL)
            }
        })?
        .to_owned();
    if app.fleet.revoke(device_id.clone()).await? {
        // What the device still listens to ends now, not when it next asks.
        let _ = app.door.revoked.send(device_id.clone());
        app.android_chip.forget(app, &device_id).await?;
        app.calls.retire_openings(app, Some(&device_id)).await?;
        Ok(())
    } else {
        Err(ApiError::new(StatusCode::NOT_FOUND, "device not found"))
    }
}

// ---- the stream of events --------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct EventsQuery {
    last_event_id: Option<u64>,
    /// The agents whose turns the connection wants to be shown as they run, by session or
    /// id, with commas between them: `*` for every one, nothing for the status lines alone.
    /// A connection that does not say `live` at all is sent no `live` events.
    live: Option<String>,
    /// `1`: a `transcript-updated` carries the rows it stands for, where they are few and small
    /// (feature `events_rows`).
    rows: Option<String>,
    /// `0`: the rows leave out what a watcher or the Host's own routine began, as `/log`'s
    /// `include_automated=0` (feature `events_rows_options`).
    rows_automated: Option<String>,
    /// `auto`: the rows follow the chat's coordination setting, as `/log`'s `coordination=auto`
    /// (feature `events_rows_options`).
    rows_coordination: Option<String>,
    /// `1`: a resume and a lag are caught up compacted, told first, and never cut; no replay
    /// without `Last-Event-ID` (feature `compact_resume`).
    compact: Option<String>,
    /// `1`: the stream says its id first, and `POST /events/{id}/live` changes what it follows
    /// (feature `events_live_change`).
    live_change: Option<String>,
    /// `1`: of a chat not both followed and on screen the stream sends a preview in place of
    /// its changes (feature `events_chat_previews`).
    chat_previews: Option<String>,
    /// The chats whose panes are on screen, as `live` names them: shown whole where followed
    /// too (feature `events_chat_previews`).
    visible: Option<String>,
    /// Comma-separated optional module keys whose SSE frames should be skipped on this stream
    /// (e.g. `teams,stories,dashboards,intentions,calls,voice,janitors`). Core events and
    /// heartbeats are never excluded.
    exclude_modules: Option<String>,
}

/// Whether a query's option is set.
fn opted(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1" | "true" | "yes"))
}

/// A list of sessions or agent ids in a request's body, as `live=` names them; `None` where
/// it is not a list of texts.
fn names_in(value: &Value) -> Option<Vec<&str>> {
    value
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<&str>>>()
}

/// A set of chats as a change answers and the stream says it: in order.
fn sorted(names: HashSet<String>) -> Vec<String> {
    let mut names: Vec<String> = names.into_iter().collect();
    names.sort();
    names
}

/// Whose stream it is, for a change of what it follows: a device by its id, the Host's
/// own token, or the agent named by its signed turn.
fn stream_owner(principal: &Principal, caller: Option<&ToolCaller>) -> Option<String> {
    match principal {
        Principal::Device { device_id, .. } => Some(format!("device:{device_id}")),
        Principal::Administrator => Some("administrator".to_string()),
        Principal::Tools => caller.map(|caller| format!("agent:{}", caller.agent_id)),
    }
}

/// `POST /events/{stream_id}/live` `{"live": [...]}`: what an open stream of the caller's follows
/// from its `live-changed` on, named as `live=` names it (feature `events_live_change`). On a
/// stream that shows previews, `"visible": [...]` sets the chats on screen with it, both taking
/// effect at the same `live-changed` (feature `events_chat_previews`). 404 for a stream that
/// ended or that another token opened.
async fn change_live(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    caller: Option<Extension<ToolCaller>>,
    Path(stream_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let Some(named) = names_in(&body["live"]) else {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "live must be a list of sessions or agent ids",
        ));
    };
    // What the body says of the chats on screen, judged by the stream once it is known to be the
    // caller's and to show previews: absent keeps them, a list (`[]` too) sets them, anything
    // else, `null` included, is refused there and ignored by any other stream.
    let visible = match body.get("visible") {
        None => crate::live_change::Visible::Kept,
        Some(value) => names_in(value).map_or(crate::live_change::Visible::NotAList, |named| {
            crate::live_change::Visible::Set(sorted(crate::live_change::followed(named)))
        }),
    };
    let live = sorted(crate::live_change::followed(named));
    let owner = stream_owner(&principal, caller.as_ref().map(|caller| &caller.0))
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "stream not found"))?;
    match app.hub.streams.change(&stream_id, &owner, live, visible) {
        crate::live_change::Changed::Taken(change) => {
            let mut answer = json!({
                "ok": true,
                "stream_id": stream_id,
                "live": change.live,
            });
            if let Some(visible) = change.visible {
                answer["visible"] = json!(visible);
            }
            Ok(Json(answer))
        }
        crate::live_change::Changed::Unknown => {
            Err(ApiError::new(StatusCode::NOT_FOUND, "stream not found"))
        }
        crate::live_change::Changed::NotAList => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "visible must be a list of sessions or agent ids",
        )),
    }
}

/// The rows a `transcript-updated` stands for, as `/log` answers a delta from its `rows_from`
/// with `include_tool_details=0` and the connection's own options (`include_automated`, and
/// `coordination=auto` where asked), put in the event for a connection that asked (`carried`):
/// read once for every connection that asks with the same options, and not waited for past
/// `carried::WITHIN`. `None`: the event goes as it is.
async fn with_rows(
    app: &App,
    published: &Published,
    options: crate::carried::Options,
) -> Option<crate::carried::Carried> {
    if !published.has_rows_from {
        return None;
    }
    let read = || {
        rows_of(
            app.clone(),
            Arc::clone(&published.json),
            Arc::clone(&published.id_str),
            options,
        )
    };
    app.hub
        .carried
        .get(published.id, options, crate::carried::WITHIN, read)
        .await
}

async fn rows_of(
    app: App,
    json: Arc<str>,
    id_str: Arc<str>,
    options: crate::carried::Options,
) -> Option<crate::carried::Carried> {
    let mut event: Value = serde_json::from_str(&json).ok()?;
    if event["type"] != "transcript-updated" {
        return None;
    }
    let from = event["rows_from"].as_u64().filter(|from| *from > 0)?;
    let query = LogQuery {
        session: event["session"].as_str()?.to_string(),
        limit: Some(crate::carried::ROWS_MAX),
        after_revision: Some(from),
        include_automated: Some(if options.automated { "1" } else { "0" }.to_string()),
        include_tool_details: Some("0".to_string()),
        coordination: options.coordination.then(|| "auto".to_string()),
        ..LogQuery::default()
    };
    let session = event["session"].as_str()?.to_string();
    let answer = log_answer(&app, query).await.ok()?;
    let visibility = answer["coordination"]["visibility"]
        .as_str()
        .map(str::to_string);
    crate::carried::carry(&mut event, answer, options.coordination).then(|| {
        let json = event.to_string();
        let sse_frame = crate::hub::format_sse_frame(&json, &id_str);
        crate::carried::Carried {
            json: Arc::from(json),
            sse_frame,
            session,
            visibility,
        }
    })
}

fn numbered(published: &Published) -> axum::body::Bytes {
    published.sse_frame.clone()
}

fn unnumbered(event: &Value) -> axum::body::Bytes {
    crate::hub::format_sse_frame(&event.to_string(), "")
}

const AGENT_ROSTER_FRAME: &[u8] = b"data: {\"type\":\"agent-roster\"}\n\n";

fn sse_response<S>(frames: S) -> Response
where
    S: Stream<Item = Result<axum::body::Bytes, Infallible>> + Send + 'static,
{
    let mut response = Response::new(axum::body::Body::from_stream(frames));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

/// Whether an event is one this client is not to be told: a ring it may not be told of.
/// Checked via pre-extracted metadata so non-ring events cost a single branch.
async fn not_for(app: &App, published: &Published, principal: &str) -> bool {
    if !published.is_ring {
        return false;
    }
    let event: Value = serde_json::from_str(&published.json).unwrap_or(Value::Null);
    if event["type"] != "agent-ring" {
        return false;
    }
    if principal.is_empty() {
        return true;
    }
    // A ring is shown to whom the recovered calls say. The stream answers before the start has
    // recovered them (issue 935): a ring that comes first waits for them, and the stream behind
    // it, so that it is neither shown to the wrong reader, lost, nor told out of order.
    app.start.calls_recovered().await;
    let ring_id = event["ring_id"].as_str().unwrap_or("");
    !app.calls.shows(app, ring_id, principal).await
}

async fn events(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    caller: Option<Extension<ToolCaller>>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Response {
    // App clients mark their stream connected on a successful HTTP response.
    // Keep that boundary behind the reservation, with the usual final notice
    // if this Host stops while a client is waiting.
    let stopped = app.hub.event_numbers_pending()
        && tokio::select! {
            biased;
            () = app.hub.closing() => true,
            () = app.hub.event_numbers_ready() => false,
        };
    let frames = if stopped {
        let farewell = app
            .hub
            .farewell()
            .map(|said| Ok(crate::hub::format_sse_frame(&said, "")));
        Either::Left(stream::iter(farewell))
    } else {
        Either::Right(event_frames(app, principal, caller, headers, query))
    };
    sse_response(frames)
}

fn event_frames(
    app: App,
    principal: Principal,
    caller: Option<Extension<ToolCaller>>,
    headers: HeaderMap,
    query: EventsQuery,
) -> impl Stream<Item = Result<axum::body::Bytes, Infallible>> {
    // Rings belong to devices or the administrator, each under its own identity.
    let listener = match &principal {
        Principal::Device { device_id, .. } => device_id.clone(),
        Principal::Administrator => clarp_kernel::calls::ADMINISTRATOR.to_string(),
        Principal::Tools => String::new(),
    };
    let after = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
        .or(query.last_event_id);
    let compact = matches!(
        query.compact.as_deref().map(str::trim),
        Some("1" | "true" | "yes")
    );
    let rows = matches!(
        query.rows.as_deref().map(str::trim),
        Some("1" | "true" | "yes")
    );
    // The `/log` options the rows are read with (feature `events_rows_options`).
    let options = crate::carried::Options {
        automated: !matches!(
            query.rows_automated.as_deref().map(str::trim),
            Some("0" | "false" | "no")
        ),
        coordination: query
            .rows_coordination
            .as_deref()
            .map(str::trim)
            .is_some_and(|said| said.eq_ignore_ascii_case("auto")),
    };
    // The turns the connection asked to be shown as they run. What they show is never kept:
    // nothing of it is among what was missed.
    let wanted: Option<HashSet<String>> = query
        .live
        .map(|live| crate::live_change::followed(live.split(',')));
    // A stream that sends the chats it does not show whole as previews, and the chats on
    // screen it opened with (feature `events_chat_previews`). Only a stream that names what it
    // follows when it opens (`live=`, empty for the list alone) takes them; one without `live`
    // is an ordinary stream for as long as it lasts, whatever it is later told to follow.
    let previews = (opted(query.chat_previews.as_deref()) && wanted.is_some()).then(|| {
        let visible = query.visible.as_deref().unwrap_or("").split(',');
        crate::chat_previews::Previews::new(crate::live_change::followed(visible))
    });
    // A stream whose chats may change while it is open: its id is its first word.
    let changing = if opted(query.live_change.as_deref()) {
        stream_owner(&principal, caller.as_ref().map(|caller| &caller.0)).map(|owner| {
            let visible = previews
                .as_ref()
                .map(|previews| sorted(previews.visible.clone()));
            app.hub.streams.open(owner, visible)
        })
    } else {
        None
    };
    // A chat watched live by one of the owner's apps is a chat open on his device: its agent's
    // lanes are his while the connection lasts (the owner's rule of 25 Nov 2026). Only a paired
    // device or the Host's own token, which the app on the Host's machine presents, counts;
    // an agent's tool token never makes a chat his.
    let owners = matches!(
        principal,
        Principal::Device { .. } | Principal::Administrator
    );
    let watched = wanted.map(|wanted| {
        let marks = if owners {
            ViewMarks::start(&app, &wanted)
        } else {
            ViewMarks(None)
        };
        (wanted, app.hub.watch(), marks)
    });
    let module_filter = crate::hub::ModuleFilter::from_host_and_query(
        &app.config.modules,
        query.exclude_modules.as_deref(),
    );
    let followed = watched.as_ref().map(|(wanted, _, _)| wanted);
    let given = |published: &Published| {
        module_filter.allows(published.module) && replayed(previews.as_ref(), followed, published)
    };
    let (mut first, live, last) = if compact {
        // A client that asked to be caught up compacted and resumes having missed something is
        // told so first, then given the newest of what it missed (feature `compact_resume`,
        // issue 882). One that missed nothing, or names no event (it reads the snapshot
        // anyway), is given the word to look at everything.
        let resumed = app.hub.resume(after);
        let gap = after.is_some() && (!resumed.missed.is_empty() || resumed.truncated);
        let first = if gap {
            catch_up(resumed.missed, resumed.truncated, &given)
        } else {
            VecDeque::from([Frame::Ready(axum::body::Bytes::from_static(
                AGENT_ROSTER_FRAME,
            ))])
        };
        (first, resumed.live, resumed.head)
    } else {
        // First what the client missed, then the word to look at everything: whatever happened
        // while it was away for longer than the hub remembers, the snapshot and the
        // conversations will tell. Older apps take that word as the end of the replay.
        let (missed, live) = app.hub.subscribe(after);
        let mut first = VecDeque::with_capacity(missed.len() + 1);
        for published in &missed {
            if given(published) {
                first.push_back(Frame::of(published));
            }
        }
        first.push_back(Frame::Ready(axum::body::Bytes::from_static(
            AGENT_ROSTER_FRAME,
        )));
        (first, live, 0)
    };
    if let Some(held) = &changing {
        first.push_front(Frame::Ready(unnumbered(
            &json!({ "type": "stream", "stream_id": held.id }),
        )));
    }
    let clock = app.clock.clone();
    // The stream ends the moment the Host is told to stop, not when its process is gone: its
    // apps reconnect to the next Host about five seconds sooner (issue 880).
    let closing = Some(Box::pin(app.hub.closing()));
    stream::unfold(
        (
            first,
            live,
            watched,
            closing,
            last,
            HashMap::new(),
            changing,
            previews,
        ),
        move |(
            mut first,
            mut live,
            mut watched,
            mut closing,
            mut last,
            mut read_under,
            mut changing,
            mut previews,
        )| {
            let clock = clock.clone();
            let (app, listener) = (app.clone(), listener.clone());
            async move {
                // A heartbeat is due this long after the last thing that was sent, whatever was
                // heard meanwhile and was not for this connection.
                let beat_at = tokio::time::Instant::now() + HEARTBEAT;
                loop {
                    // What waits to be sent goes in its order. A replayed ring is judged here, when
                    // its turn comes: what came before it is sent already, and what comes after it
                    // waits behind it (issue 935).
                    let hidden = |published: Arc<Published>| {
                        let (app, listener) = (app.clone(), listener.clone());
                        async move { not_for(&app, &published, &listener).await }
                    };
                    if let Some(event) = next_frame(&mut first, hidden).await {
                        return Some((
                            Ok(event),
                            (
                                first, live, watched, closing, last, read_under, changing, previews,
                            ),
                        ));
                    }
                    // The Host stopped and its last word was sent: the stream ends.
                    let stopping = closing.as_mut()?;
                    // What a turn shows, for a connection that asked for it; for one that did
                    // not, a wait that never ends.
                    let shown = async {
                        match watched.as_mut() {
                            Some((_, shown, _)) => shown.recv().await,
                            None => std::future::pending().await,
                        }
                    };
                    // A change of what it follows, for a stream that may be changed.
                    let changed = async {
                        match changing.as_mut() {
                            Some(held) => held.changes.changed().await.is_ok(),
                            None => std::future::pending().await,
                        }
                    };
                    // The chat previews that are due, each made as its agent stands now: before
                    // anything else that waits, so that a busy Host never holds them back.
                    if let Some(previews) = previews.as_mut()
                        && previews
                            .next_due()
                            .is_some_and(|at| at <= tokio::time::Instant::now())
                    {
                        let directory = app.fleet.directory();
                        let now = tokio::time::Instant::now();
                        for preview in previews.take_due(&directory, now) {
                            first.push_back(Frame::Ready(unnumbered(&preview)));
                        }
                        continue;
                    }
                    // The next chat preview that is due, for a stream that shows them.
                    let due_at = previews
                        .as_ref()
                        .and_then(crate::chat_previews::Previews::next_due);
                    let due = async {
                        match due_at {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    };
                    let heard = tokio::time::timeout_at(beat_at, async {
                        tokio::select! {
                            biased;
                            () = stopping => Heard::Closing,
                            published = live.recv() => Heard::Event(published),
                            open = changed => Heard::Changed(open),
                            shown = shown => Heard::Shown(shown),
                            () = due => Heard::Due,
                        }
                    })
                    .await;
                    let event = match heard {
                        Ok(Heard::Event(Ok(published))) => {
                            // What this connection stands at, for a catch-up after a lag.
                            if published.id != 0 {
                                last = last.max(published.id);
                            }
                            // Skip SSE frames belonging to disabled Host modules or client-excluded
                            // optional modules while keeping `last` monotonic for catch-up/resume.
                            if !module_filter.allows(published.module) {
                                continue;
                            }
                            // Of a chat it previews, the change is folded into its preview; a
                            // send's receipt goes on as well.
                            if let Some(previews) = previews.as_mut() {
                                let followed = watched.as_ref().map(|(wanted, _, _)| wanted);
                                let fate = crate::chat_previews::fate_meta(
                                    published.preview.as_ref(),
                                    |chat| previews.full(followed, chat),
                                );
                                match fate {
                                    crate::chat_previews::Fate::Send => {}
                                    crate::chat_previews::Fate::SendAndPreview(chat) => {
                                        previews.changed(chat, tokio::time::Instant::now());
                                    }
                                    crate::chat_previews::Fate::Preview(chat) => {
                                        previews.changed(chat, tokio::time::Instant::now());
                                        continue;
                                    }
                                }
                            }
                            // A ring this client may not be told of is passed over.
                            if not_for(&app, &published, &listener).await {
                                continue;
                            }
                            // What it stands for, to a connection that asked for its rows.
                            let carried = if rows {
                                with_rows(&app, &published, options).await
                            } else {
                                None
                            };
                            // Rows read under another coordination visibility than this
                            // connection's last rows of the chat are not carried: the client
                            // reads `/log`, which tells it to read the chat anew
                            // (`replace_required`), as it would have without the rows.
                            let carried = carried.filter(|carried| {
                                let Some(visibility) = &carried.visibility else {
                                    return true;
                                };
                                let before: Option<String> =
                                    read_under.insert(carried.session.clone(), visibility.clone());
                                before.is_none_or(|before| before == *visibility)
                            });
                            match carried {
                                Some(carried) => carried.sse_frame,
                                None => numbered(&published),
                            }
                        }
                        Ok(Heard::Shown(Ok(shown))) => {
                            let wanted = watched.as_ref().map(|(wanted, _, _)| wanted);
                            let told = match previews.as_mut() {
                                // A chat it previews is sent its turn ops alone; its status
                                // goes into its preview.
                                Some(previews) => {
                                    let chat = crate::chat_previews::Chat {
                                        session: shown.session.clone(),
                                        agent_id: shown.agent_id.clone(),
                                    };
                                    let whole = previews.full(wanted, &chat);
                                    if !whole {
                                        previews.changed(chat, tokio::time::Instant::now());
                                    }
                                    shown.for_previews_frame(whole)
                                }
                                None => wanted.and_then(|wanted| shown.for_one_frame(wanted)),
                            };
                            match told {
                                Some(frame) => frame,
                                // Not for this connection.
                                None => continue,
                            }
                        }
                        // A preview is due: made at the top of the loop.
                        Ok(Heard::Due) => continue,
                        // A client that fell too far behind and asked to be caught up is not cut
                        // off: it is told so, given the newest of what it missed from the kept
                        // events, and goes on live (feature `compact_resume`). Of what turns
                        // showed it asks anew: the next `live` event's `lseq` shows it the gap.
                        Ok(Heard::Event(Err(RecvError::Lagged(_)))) if compact => {
                            let caught = app.hub.resume(Some(last));
                            live = caught.live;
                            last = caught.head;
                            // The app reads the snapshot after it: no preview is due for what
                            // came before, and the next of each chat says all of it.
                            if let Some(previews) = previews.as_mut() {
                                previews.resynced();
                            }
                            let followed = watched.as_ref().map(|(wanted, _, _)| wanted);
                            let given = |published: &Published| {
                                module_filter.allows(published.module)
                                    && replayed(previews.as_ref(), followed, published)
                            };
                            first = catch_up(caught.missed, caught.truncated, &given);
                            continue;
                        }
                        Ok(Heard::Shown(Err(RecvError::Lagged(_)))) if compact => continue,
                        // Any other client that fell too far behind is cut off, as always. It
                        // reconnects, and what it missed is given to it then; of what turns showed
                        // it asks anew.
                        Ok(
                            Heard::Event(Err(RecvError::Lagged(_) | RecvError::Closed))
                            | Heard::Shown(Err(RecvError::Lagged(_) | RecvError::Closed)),
                        ) => return None,
                        // The Host stops: its last word, where it said one (`host-updating`,
                        // feature `agent_availability`), and then the stream ends.
                        Ok(Heard::Closing) => {
                            closing = None;
                            crate::hub::format_sse_frame(&app.hub.farewell()?, "")
                        }
                        // From here on it follows what it was told, and says so.
                        Ok(Heard::Changed(true)) => {
                            let change = changing
                                .as_mut()
                                .and_then(|held| held.changes.borrow_and_update().clone());
                            let named = change
                                .as_ref()
                                .map(|change| change.live.clone())
                                .unwrap_or_default();
                            let wanted =
                                crate::live_change::followed(named.iter().map(String::as_str));
                            // Both sets take effect here together: a chat now shown whole is
                            // previewed no more from this event on.
                            let visible = change.and_then(|change| change.visible);
                            if let (Some(previews), Some(visible)) =
                                (previews.as_mut(), visible.as_ref())
                            {
                                let on = crate::live_change::followed(
                                    visible.iter().map(String::as_str),
                                );
                                previews.moved(Some(&wanted), on);
                            }
                            let marks = if owners {
                                ViewMarks::start(&app, &wanted)
                            } else {
                                ViewMarks(None)
                            };
                            match watched.as_mut() {
                                Some((held, _, held_marks)) => {
                                    *held = wanted;
                                    *held_marks = marks;
                                }
                                None => watched = Some((wanted, app.hub.watch(), marks)),
                            }
                            let mut said = json!({ "type": "live-changed", "live": named });
                            if let Some(visible) = visible {
                                said["visible"] = json!(visible);
                            }
                            unnumbered(&said)
                        }
                        Ok(Heard::Changed(false)) => {
                            changing = None;
                            continue;
                        }
                        Err(_) => axum::body::Bytes::from(format!(
                            "event: heartbeat\ndata: {{\"type\":\"heartbeat\",\"ts\":{}}}\n\n",
                            clock.now_ms()
                        )),
                    };
                    return Some((
                        Ok(event),
                        (
                            first, live, watched, closing, last, read_under, changing, previews,
                        ),
                    ));
                }
            }
        },
    )
}

/// Whether a replay or a catch-up gives an event: on a stream that shows previews, not the
/// changes of a chat it previews (feature `events_chat_previews`), of which the snapshot the app
/// reads after it says the newest. A send's receipt is given as every other event is; no
/// preview is made for it, since the snapshot read after the replay says the chat as it is now.
fn replayed(
    previews: Option<&crate::chat_previews::Previews>,
    followed: Option<&HashSet<String>>,
    published: &Published,
) -> bool {
    previews.is_none_or(|previews| {
        !matches!(
            crate::chat_previews::fate_meta(published.preview.as_ref(), |chat| {
                previews.full(followed, chat)
            }),
            crate::chat_previews::Fate::Preview(_)
        )
    })
}

/// What a connection is given of a gap: the marker, then the newest of what it missed, each with
/// its own number, in order, then the word to look at everything that ends every replay (feature
/// `compact_resume`): the marker only says where the catch-up starts.
fn catch_up(
    missed: Vec<Arc<Published>>,
    truncated: bool,
    replayed: &(dyn Fn(&Published) -> bool + Sync),
) -> VecDeque<Frame> {
    let (given, skipped) = crate::catch_up::compacted(missed);
    // On a stream that shows previews, what a preview stands for is not given either.
    let (given, previewed): (Vec<_>, Vec<_>) = given.into_iter().partition(|p| replayed(p));
    let skipped = skipped + previewed.len();
    let mut out = VecDeque::with_capacity(given.len() + 2);
    out.push_back(Frame::Ready(unnumbered(&crate::catch_up::marker(
        truncated, skipped,
    ))));
    for published in &given {
        out.push_back(Frame::of(published));
    }
    out.push_back(Frame::Ready(axum::body::Bytes::from_static(
        AGENT_ROSTER_FRAME,
    )));
    out
}

/// A frame a stream still has to send, in order: one that is ready, or an event that may be a
/// ring, judged for its reader only when its turn comes ([`not_for`], issue 935). A ring that
/// waits for the calls to be recovered then holds only what comes after it, never the stream's
/// answer or what was ready before it.
enum Frame {
    Ready(axum::body::Bytes),
    Judged(Arc<Published>),
}

/// The next of the frames that wait to be sent, in their order: a frame that may be a ring is
/// judged when its turn comes, and passed over where `hidden` says its reader may not be told of
/// it. `None` once none waits.
async fn next_frame<F, Judging>(
    first: &mut VecDeque<Frame>,
    mut hidden: F,
) -> Option<axum::body::Bytes>
where
    F: FnMut(Arc<Published>) -> Judging,
    Judging: std::future::Future<Output = bool>,
{
    while let Some(frame) = first.pop_front() {
        match frame {
            Frame::Ready(event) => return Some(event),
            Frame::Judged(published) => {
                if !hidden(published.clone()).await {
                    return Some(numbered(&published));
                }
            }
        }
    }
    None
}

impl Frame {
    fn of(published: &Arc<Published>) -> Self {
        if published.is_ring {
            Self::Judged(published.clone())
        } else {
            Self::Ready(numbered(published))
        }
    }
}

/// Marks the chats a connection watches live as open, for their agents' lanes, every
/// `lane::VIEW_MARK_EVERY` while the connection lasts. Ends with the connection.
struct ViewMarks(Option<tokio::task::JoinHandle<()>>);

impl ViewMarks {
    fn start(app: &App, sessions: &HashSet<String>) -> Self {
        let agents: Vec<String> = sessions
            .iter()
            .filter_map(|session| app.member(session))
            .map(|member| member.record.agent_id.clone())
            .collect();
        if agents.is_empty() {
            return Self(None);
        }
        let run = app.config.run_dir.clone();
        Self(Some(tokio::spawn(async move {
            loop {
                let (run, agents) = (run.clone(), agents.clone());
                let _ = tokio::task::spawn_blocking(move || {
                    for agent in &agents {
                        crate::lane::mark_owners_view(&run, agent);
                    }
                })
                .await;
                tokio::time::sleep(crate::lane::VIEW_MARK_EVERY).await;
            }
        })))
    }
}

impl Drop for ViewMarks {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

/// What a connection that listens heard: an event every connection is sent, or something a
/// turn shows.
enum Heard {
    Event(Result<Arc<Published>, RecvError>),
    Shown(Result<Arc<crate::hub::Shown>, RecvError>),
    /// The Host is stopping: the stream ends (issue 880).
    Closing,
    /// What the stream follows was changed (`true`), or can no longer be (`false`).
    Changed(bool),
    /// A chat preview is due (feature `events_chat_previews`).
    Due,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    /// Issue 935: a replay or catch-up is made without judging anything, and a ring in it is
    /// judged only when its turn comes. A ring whose judging waits for the calls to be recovered
    /// holds what comes after it on its stream, in order, never what came before it: the marker
    /// of a compact catch-up and the events before the ring are sent while it waits.
    #[tokio::test]
    async fn a_ring_in_a_replay_holds_only_what_comes_after_it() {
        let event = |id: u64, json: Value| Arc::new(Published::from_value(id, 0, &json));
        let missed = vec![
            event(7, json!({"type": "agent-activity", "session": "a"})),
            event(8, json!({"type": "agent-ring", "ring_id": "r-1"})),
            event(9, json!({"type": "agent-state", "session": "b"})),
        ];
        let mut first = catch_up(missed, true, &|_: &Published| true);
        let (recovered, calls) = tokio::sync::watch::channel(false);
        let judged = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hidden = {
            let judged = judged.clone();
            move |_ring: Arc<Published>| {
                let (mut calls, judged) = (calls.clone(), judged.clone());
                async move {
                    let _ = calls.wait_for(|recovered| *recovered).await;
                    judged.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    // This reader may be told of it.
                    false
                }
            }
        };
        let said =
            |event: Option<axum::body::Bytes>| String::from_utf8(event.unwrap().to_vec()).unwrap();
        // The marker, then the event before the ring, while the calls are not recovered.
        assert!(said(next_frame(&mut first, hidden.clone()).await).contains("resync"));
        assert!(said(next_frame(&mut first, hidden.clone()).await).contains("agent-activity"));
        // The ring waits, and what comes after it with it.
        let mut held = Box::pin(next_frame(&mut first, hidden.clone()));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), held.as_mut())
                .await
                .is_err()
        );
        assert_eq!(judged.load(std::sync::atomic::Ordering::SeqCst), 0);
        recovered.send_replace(true);
        assert!(said(held.await).contains("agent-ring"));
        assert!(said(next_frame(&mut first, hidden.clone()).await).contains("agent-state"));
        assert!(said(next_frame(&mut first, hidden.clone()).await).contains("agent-roster"));
        assert!(next_frame(&mut first, hidden).await.is_none());
        assert_eq!(judged.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn transfer_coding_is_refused_without_polling_even_one_body_frame() {
        use axum::body::{Body, Bytes};
        use tower::ServiceExt;
        let router = Router::new()
            .fallback(|| async { StatusCode::OK })
            .layer(middleware::from_fn(declared_framing));
        for method in [Method::GET, Method::POST, Method::DELETE] {
            for n in [2, clarp_kernel::request_body::JSON_LIMIT + 1] {
                let read = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let polled = read.clone();
                let body = Body::from_stream(futures_util::stream::once(async move {
                    polled.store(true, std::sync::atomic::Ordering::SeqCst);
                    let mut payload = vec![b' '; n];
                    payload[..2].copy_from_slice(b"{}");
                    Ok::<Bytes, std::convert::Infallible>(Bytes::from(payload))
                }));
                let req = Request::builder()
                    .method(method.clone())
                    .uri("/unregistered")
                    .header(header::TRANSFER_ENCODING, "chunked")
                    .body(body)
                    .unwrap();
                let reply = router.clone().oneshot(req).await.unwrap();
                assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
                assert_eq!(reply.headers()[header::CONNECTION], "close");
                assert!(!read.load(std::sync::atomic::Ordering::SeqCst));
            }
        }
    }

    use axum::http::HeaderValue;

    use super::*;

    /// Issue 882: a stream that falls too far behind is cut off as always, unless it asked to be
    /// caught up (`compact=1`); then it is told so on the same stream and goes on.
    #[tokio::test]
    async fn a_stream_that_falls_behind_is_cut_unless_it_asked_to_be_caught_up() {
        use futures_util::StreamExt;

        /// The next part the stream sends, waited for at most 5 s; `None` once it ended.
        async fn next(body: &mut axum::body::BodyDataStream) -> Option<String> {
            tokio::time::timeout(Duration::from_secs(5), body.next())
                .await
                .expect("the stream says something within 5 s")
                .map(|part| String::from_utf8(part.unwrap().to_vec()).unwrap())
        }

        let place = crate::unkept::at_the_port::place("compact-lag");
        let app = place.app().await;
        for compact in [false, true] {
            let query = EventsQuery {
                last_event_id: None,
                live: None,
                rows: None,
                rows_automated: None,
                rows_coordination: None,
                compact: compact.then(|| "1".to_string()),
                live_change: None,
                chat_previews: None,
                visible: None,
                exclude_modules: None,
            };
            let answer = events(
                State(app.clone()),
                Extension(Principal::Administrator),
                None,
                HeaderMap::new(),
                Query(query),
            )
            .await
            .into_response();
            let mut body = answer.into_body().into_data_stream();
            // Until the word to look at everything, the stream is as before.
            loop {
                let part = next(&mut body).await.expect("the replay and its word");
                if part.contains("\"agent-roster\"") && !part.contains("event_id") {
                    assert!(
                        !part.contains("resync"),
                        "a fresh stream is told no catch-up: {part}"
                    );
                    break;
                }
            }
            // Then it falls behind: more events are given out than it may wait for, while it
            // reads nothing.
            let now = app.clock.now_ms();
            for n in 0..5_000 {
                app.hub.publish(json!({ "type": "flood", "n": n }), now);
            }
            if compact {
                let part = next(&mut body)
                    .await
                    .expect("a stream that asked is not cut off");
                let marker: Value =
                    serde_json::from_str(part.trim_start_matches("data: ").trim()).unwrap();
                assert_eq!(
                    (&marker["type"], &marker["resync"], &marker["truncated"]),
                    (&json!("agent-roster"), &json!(true), &json!(false)),
                    "{part}"
                );
                // The catch-up ends with the plain word, as every replay does, and it goes on
                // live after it.
                let after = app
                    .hub
                    .publish(json!({ "type": "after the catch-up" }), now);
                let (mut ended, mut heard) = (false, false);
                for _ in 0..6_000 {
                    let Some(part) = next(&mut body).await else {
                        break;
                    };
                    if part.contains("\"agent-roster\"")
                        && !part.contains("resync")
                        && !part.contains("event_id")
                    {
                        ended = true;
                    }
                    if part.contains(&format!("\"event_id\":{after}")) {
                        heard = true;
                        break;
                    }
                }
                assert!(ended, "the catch-up ends with the plain agent-roster");
                assert!(heard, "the stream goes on live after the catch-up");
            } else {
                // A stream that did not ask ends, as always: the app reconnects.
                let mut ended = false;
                for _ in 0..6_000 {
                    match next(&mut body).await {
                        None => {
                            ended = true;
                            break;
                        }
                        Some(part) => assert!(!part.contains("resync"), "{part}"),
                    }
                }
                assert!(ended, "a stream that did not ask is cut off");
            }
        }
    }

    #[tokio::test]
    async fn experience_watch_signals_follow_device_identity_and_the_refused_agent() {
        use clarp_kernel::agent_moves::Target;
        use clarp_kernel::conversation::Entry;

        let place = crate::unkept::at_the_port::place("experience-signals");
        let app = place.app().await;
        let now = app.clock.now_ms();
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-clarp-client",
            HeaderValue::from_static("ios/130 contract=125"),
        );
        for n in 0..27 {
            app.experience
                .device_request("device-a", &headers, true, now - n * 4_000);
        }
        headers.insert(
            "x-clarp-client",
            HeaderValue::from_static("android/42 contract=121"),
        );
        app.experience
            .device_request("device-b", &headers, true, now);
        let launches = app.experience.relaunches(now - 120_000, now);
        assert_eq!(launches["device-a"].legacy_requests, 27);
        assert_eq!(launches["device-a"].build, "130");
        assert_eq!(launches["device-a"].contract, Some(125));
        assert_eq!(launches["device-b"].legacy_requests, 1);
        assert!(app.experience.relaunches(now + 1, now + 60_000).is_empty());

        for name in ["Speaker", "Mover"] {
            app.fleet
                .create(CreateAgentRequest {
                    name: name.into(),
                    backend: Some("scripted".into()),
                    ..CreateAgentRequest::default()
                })
                .await
                .unwrap()
                .unwrap();
        }
        let mover = app.member("mover").unwrap();
        mover
            .agent
            .set_move(Some(Target {
                host: "another-host".into(),
                id: "another-agent".into(),
            }))
            .await
            .unwrap();
        let request = SendRequest {
            session: "speaker".into(),
            text: "Mover, check the build".into(),
            hands_free: Some(true),
            ..SendRequest::default()
        };
        let answer = send(
            State(app.clone()),
            Extension(Principal::Administrator),
            HeaderMap::new(),
            Json(request.clone()),
        )
        .await;
        assert_eq!(answer.status(), StatusCode::CONFLICT);
        let other = SendRequest {
            origin: Some("agent".into()),
            ..request
        };
        let answer = send(
            State(app.clone()),
            Extension(Principal::Administrator),
            HeaderMap::new(),
            Json(other),
        )
        .await;
        assert_eq!(answer.status(), StatusCode::CONFLICT);
        assert_eq!(
            app.experience.refusals(now, now),
            std::collections::BTreeMap::from([(mover.record.agent_id.clone(), 1)])
        );

        crate::experience_watch::tell(
            &app,
            "speaker",
            "watch-notice".into(),
            "Queue stalled.".into(),
        )
        .await
        .unwrap();
        let owner = app.member("speaker").unwrap();
        let row = owner
            .agent
            .row("u-watch-notice".into())
            .await
            .unwrap()
            .unwrap();
        let Entry::Message(message) = row.entry else {
            panic!("the watcher sends a message")
        };
        assert_eq!(message.origin.name(), "agent");
        assert_eq!(message.sender.unwrap().name, "experience-watch");
        assert!(!message.speak);
    }

    /// A send is answered aloud only when it asks for it, whoever sent it: a person's send
    /// that says nothing is answered in text. A person's words in a call are speech, answered
    /// aloud unless the app says otherwise.
    #[tokio::test]
    async fn a_send_is_spoken_only_when_it_asks_or_a_person_speaks_in_a_call() {
        use clarp_kernel::conversation::Entry;

        let place = crate::unkept::at_the_port::place("spoken-when-asked");
        let app = place.app().await;
        // An engine of speech is set up: what the app asks decides (issue 802 below).
        let owners = app.config.speech_keys.clone().unwrap();
        std::fs::write(
            &owners,
            "[tts]\nprovider='cartesia'\nfallback='none'\n[cartesia]\napi_key='fixture'\n",
        )
        .unwrap();
        let cases = [
            ("unsaid", None, None, None, false),
            ("asked", Some(true), None, None, true),
            ("refused", Some(false), None, None, false),
            ("scheduled", None, Some("schedule"), None, false),
            ("scheduled-aloud", Some(true), Some("schedule"), None, true),
            ("in-a-call", None, None, Some("call-1"), true),
            ("quiet-in-a-call", Some(false), None, Some("call-1"), false),
            (
                "an-agent-in-a-call",
                None,
                Some("agent"),
                Some("call-1"),
                false,
            ),
        ];
        for (id, asked, origin, call, spoken) in cases {
            // An agent of its own for each, idle: its message's row is written as it is sent.
            let record = app
                .fleet
                .create(CreateAgentRequest {
                    name: format!("Listener {id}"),
                    backend: Some("scripted".into()),
                    ..CreateAgentRequest::default()
                })
                .await
                .unwrap()
                .unwrap();
            let request = SendRequest {
                session: record.session.clone(),
                text: format!("words of {id}"),
                client_msg_id: Some(id.into()),
                synthesize_audio: asked,
                origin: origin.map(str::to_string),
                call_id: call.map(str::to_string),
                ..SendRequest::default()
            };
            send_message(&app, request).await.unwrap();
            let member = app.member(&record.session).unwrap();
            let row = member.agent.row(format!("u-{id}")).await.unwrap();
            let Some(Entry::Message(message)) = row.map(|row| row.entry) else {
                panic!("{id}: the message is in the conversation")
            };
            assert_eq!(message.speak, spoken, "{id}");
        }
        // With no engine set up, nothing could speak the agent: a send that asks for its
        // answer aloud is not framed as spoken (issue 802).
        std::fs::remove_file(&owners).unwrap();
        let record = app
            .fleet
            .create(CreateAgentRequest {
                name: "Listener unset".into(),
                backend: Some("scripted".into()),
                ..CreateAgentRequest::default()
            })
            .await
            .unwrap()
            .unwrap();
        let request = SendRequest {
            session: record.session.clone(),
            text: "words".into(),
            client_msg_id: Some("unset".into()),
            synthesize_audio: Some(true),
            ..SendRequest::default()
        };
        send_message(&app, request).await.unwrap();
        let member = app.member(&record.session).unwrap();
        let row = member.agent.row("u-unset".to_string()).await.unwrap();
        let Some(Entry::Message(message)) = row.map(|row| row.entry) else {
            panic!("the message is in the conversation")
        };
        assert!(!message.speak);
    }

    #[tokio::test]
    async fn a_row_committed_after_a_log_page_is_in_the_next_delta() {
        let place = crate::unkept::at_the_port::place("log-cursor");
        let app = place.app().await;
        let record = app
            .fleet
            .create(CreateAgentRequest {
                name: "Cursor".into(),
                backend: Some("scripted".into()),
                ..CreateAgentRequest::default()
            })
            .await
            .unwrap()
            .unwrap();
        let member = app.anyone(&record.session).unwrap();
        let agent = &member.agent;
        for id in ["first", "second", "third"] {
            assert!(agent.note(id.into(), id.into()).await.unwrap());
        }

        let tail = agent.tail(10, Which::All).await.unwrap();
        let first = tail.entries[0].revision;
        let second = tail.entries[1].revision;
        let third = tail.entries[2].revision;
        let older = agent
            .before("third".into(), 1, Which::All)
            .await
            .unwrap()
            .unwrap();
        let full = agent.after(first, 10, Which::All).await.unwrap();
        let capped = agent.after(first, 1, Which::All).await.unwrap();

        // The actor has supplied the rows, but the edge has not read its view
        // to render the response. Commit through the same mailbox in that gap.
        assert!(
            agent
                .note("later".into(), "arrived during the read".into())
                .await
                .unwrap()
        );
        let view = agent.view();
        assert!(view.status.head_revision > third);

        for (page, cursor, more, expected) in [
            (tail, third, false, &["later"][..]),
            (older, third, true, &["later"][..]),
            (full, third, false, &["later"][..]),
            (capped, second, true, &["third", "later"][..]),
        ] {
            let rendered = wire::log_response(&record, &view.status, &page, false, false);
            assert_eq!(rendered["latest_revision"], cursor);
            assert_eq!(rendered["has_more"], more);
            let query = serde_json::from_value(json!({
                "session": record.session,
                "after_revision": rendered["latest_revision"],
            }))
            .unwrap();
            let response = log(
                State(app.clone()),
                Extension(Principal::Administrator),
                Query(query),
                HeaderMap::new(),
            )
            .await
            .unwrap();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let delta: Value = serde_json::from_slice(&body).unwrap();
            let rows = delta["turns"].as_array().unwrap();
            let ids: Vec<_> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
            assert_eq!(ids.as_slice(), expected);
            assert_eq!(delta["latest_revision"], view.status.head_revision);
        }
    }

    #[test]
    fn a_token_is_read_from_the_header_and_from_the_cookie() {
        assert_eq!(bearer("Bearer h-token"), Some("h-token"));
        assert_eq!(bearer("  bearer   h-token  "), Some("h-token"));
        assert_eq!(bearer("BEARER h-token"), Some("h-token"));
        assert_eq!(bearer("Bearer"), None);
        assert_eq!(bearer("Basic h-token"), None);
        assert_eq!(bearer("Bearerh-token"), None);
        assert_eq!(bearer(""), None);
        assert_eq!(cookie("x=1; claude_pwa_token=c-token"), Some("c-token"));
        assert_eq!(cookie("claude_pwa_token= c-token ; y=2"), Some("c-token"));
        assert_eq!(cookie("x=1; y=2"), None);
        assert_eq!(cookie(""), None);
    }

    #[test]
    fn a_request_is_counted_for_whom_a_proxy_on_this_machine_says_it_asks() {
        let from = |peer: Option<&str>, headers: &[(&str, &str)]| {
            let mut request = Request::new(axum::body::Body::empty());
            for (name, value) in headers {
                let name = axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap();
                request
                    .headers_mut()
                    .insert(name, HeaderValue::from_str(value).unwrap());
            }
            if let Some(peer) = peer {
                let peer: SocketAddr = format!("{peer}:4711").parse().unwrap();
                request.extensions_mut().insert(ConnectInfo(peer));
            }
            (is_local_request(&request), failure_source_of(&request))
        };
        // A program on this machine, and one elsewhere.
        assert_eq!(
            from(Some("127.0.0.1"), &[]),
            (true, "127.0.0.1".to_string())
        );
        assert_eq!(from(Some("10.0.0.5"), &[]), (false, "10.0.0.5".to_string()));
        // A proxy on this machine hands on what somebody else asked.
        let handed_on = [("x-forwarded-for", "203.0.113.7")];
        assert_eq!(
            from(Some("127.0.0.1"), &handed_on),
            (false, "203.0.113.7".to_string())
        );
        // A caller from elsewhere is not believed about whom it asks for.
        assert_eq!(
            from(Some("10.0.0.5"), &handed_on),
            (false, "10.0.0.5".to_string())
        );
        // What the relay's connector hands in has no socket: it is never local, whatever
        // it carries, and it is counted for whom the relay says it asks.
        assert_eq!(from(None, &[]), (false, "127.0.0.1".to_string()));
        assert_eq!(from(None, &handed_on), (false, "203.0.113.7".to_string()));
        // A page loaded from elsewhere that asks this machine is not this machine.
        assert!(!from(Some("127.0.0.1"), &[("origin", "https://evil.example")]).0);
        assert!(from(Some("127.0.0.1"), &[("origin", "http://localhost:7690")]).0);
    }

    #[test]
    fn the_door_tells_an_asker_that_fails_too_often_to_wait() {
        let door = Door::default();
        for _ in 0..20 {
            assert!(door.refused("203.0.113.7", "too many").is_none());
        }
        let wait = door.refused("203.0.113.7", "too many").unwrap();
        assert_eq!(wait.status(), StatusCode::TOO_MANY_REQUESTS);
        let seconds = wait.headers()[header::RETRY_AFTER].to_str().unwrap();
        assert!(matches!(seconds, "60" | "59"), "{seconds}");
        // Another asker is not kept waiting for it.
        assert!(door.refused("198.51.100.1", "too many").is_none());
    }

    #[test]
    fn a_limited_device_may_read_and_send_and_nothing_else() {
        let limited = Principal::Device {
            device_id: "device_1".to_string(),
            scope: Scope::Limited,
        };
        let full = Principal::Device {
            device_id: "device_2".to_string(),
            scope: Scope::Full,
        };
        for (method, path, kept_out) in [
            (Method::GET, "/log", false),
            (Method::GET, "/agents/snapshot", false),
            (Method::GET, "/agents/echo", true),
            (Method::GET, "/agents/archived", true),
            (Method::POST, "/send", false),
            (Method::POST, "/select", false),
            (Method::POST, "/stop", true),
            (Method::POST, "/agents", true),
            (Method::DELETE, "/agents/echo", true),
            (Method::GET, "/paired-devices", true),
            (Method::POST, "/paired-devices/revoke", false),
            (Method::POST, "/pairing/issue", true),
            (Method::GET, "/dirs", true),
            (Method::GET, "/past-sessions", true),
            (Method::GET, "/terminal/echo", true),
            (Method::GET, "/terminal/", true),
            (Method::GET, "/terminal", true),
            (Method::GET, "/server-terminal", true),
            (Method::GET, "/personalities/settings", true),
            (Method::GET, "/automation-settings", true),
            (Method::GET, "/agent-files", true),
            (Method::GET, "/agent-file", true),
            (Method::GET, "/backend-auth", true),
            (Method::GET, "/orchestrator/settings", true),
            (Method::GET, "/orchestrator", true),
            (Method::GET, "/calls", true),
            (Method::GET, "/voice-humanness", false),
            (Method::GET, "/persona-avatars/persona-1", true),
            (Method::POST, "/personas", true),
        ] {
            assert_eq!(
                out_of_scope(&limited, &method, path),
                kept_out,
                "{method} {path}"
            );
            assert!(!out_of_scope(&full, &method, path), "{method} {path}");
            assert!(!out_of_scope(&Principal::Administrator, &method, path));
            assert!(!out_of_scope(&Principal::Tools, &method, path));
        }
    }

    #[test]
    fn an_agents_tools_are_asked_for_from_this_machine_and_by_no_device() {
        let full = Principal::Device {
            device_id: "device_2".to_string(),
            scope: Scope::Full,
        };
        let path = "/tools/run";
        assert!(!out_of_scope(&Principal::Tools, &Method::POST, path));
        assert!(!out_of_scope(
            &Principal::Administrator,
            &Method::POST,
            path
        ));
        assert!(out_of_scope(&full, &Method::POST, path));
    }

    #[test]
    fn a_pairing_link_carries_its_values_whole() {
        assert_eq!(
            ids::in_a_link("Clarp Host (Rust)"),
            "Clarp%20Host%20%28Rust%29"
        );
        assert_eq!(
            ids::in_a_link("https://host.example:7690"),
            "https%3A%2F%2Fhost.example%3A7690"
        );
        assert_eq!(ids::in_a_link("clp_Abc-123_x.y~z"), "clp_Abc-123_x.y~z");
    }

    #[test]
    fn tokens_are_compared_whole() {
        assert!(same_token("secret", "secret"));
        assert!(!same_token("secret", "secre"));
        assert!(!same_token("secre", "secret"));
        assert!(!same_token("", "secret"));
        assert!(!same_token("Secret", "secret"));
    }

    #[test]
    fn quota_tracker_preserves_epoch_across_readonly_probes_and_invalidates_on_external_bump() {
        let cache = SnapshotCache::default();
        assert_eq!(cache.quota_epoch(0), None);
        let rows = Arc::new(crate::quota::Rows::unasked());
        // First read-only `quota::rows()` bumps limits.version() by +2 (0 -> 2).
        let ep1 = cache.record_quota_rows(Arc::clone(&rows), 0, 2).unwrap();
        assert_eq!(cache.quota_epoch(2), Some(ep1));
        assert!(cache.quota_matches(2, ep1));
        // A second read-only probe with identical Rows bumps 2 -> 4 without changing content epoch.
        let ep2 = cache.record_quota_rows(Arc::clone(&rows), 2, 4).unwrap();
        assert_eq!(ep2, ep1);
        assert_eq!(cache.quota_epoch(4), Some(ep1));
        assert!(cache.quota_matches(4, ep1));
        // An external quota write advances limits.version() past 4 -> immediate invalidation.
        assert_eq!(cache.quota_epoch(5), None);
        assert!(!cache.quota_matches(5, ep1));
        // A racing read (delta != 2) is never blessed into the cache.
        assert_eq!(cache.record_quota_rows(rows, 5, 8), None);
    }

    #[test]
    fn row_next_transition_ms_ignores_past_deadlines_and_tracks_future_ones() {
        let now = 1_800_000_000_000_i64;
        // Exhausted agent whose last turn ended > 5h ago: past deadline must not clamp TTL to 0.
        let exhausted_old = crate::availability::Availability {
            state: "usage_limit",
            text: "Usage limit".into(),
            since_ms: now - crate::availability::REFUSAL_SHOWN_MS - 10_000,
            back_at_ms: Some(now - 5_000),
            queue_ahead: 0,
            last_alive_ms: None,
        };
        assert_eq!(
            row_next_transition_ms(&exhausted_old, false, None, now),
            None
        );

        // Future reset time bounds TTL cleanly.
        let future_reset = crate::availability::Availability {
            state: "usage_limit",
            text: "Usage limit".into(),
            since_ms: now - 1_000,
            back_at_ms: Some(now + 4_500),
            queue_ahead: 0,
            last_alive_ms: None,
        };
        assert_eq!(
            row_next_transition_ms(&future_reset, false, None, now),
            Some(now + 4_500)
        );

        // Live busy turn transitions to unresponsive at alive + UNRESPONSIVE_AFTER_MS.
        let busy_ok = crate::availability::Availability {
            state: "ok",
            text: String::new(),
            since_ms: now - 5_000,
            back_at_ms: None,
            queue_ahead: 0,
            last_alive_ms: None,
        };
        assert_eq!(
            row_next_transition_ms(&busy_ok, true, Some(now - 10_000), now),
            Some(now - 10_000 + crate::availability::UNRESPONSIVE_AFTER_MS)
        );
    }

    #[test]
    fn backend_usage_etag_is_stable_across_observed_at_and_bounds_ttl_to_future_reset() {
        let caller = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Owner,
            limited: false,
        };
        let body_a = br#"{"backends":[],"limit_events":[],"observed_at":"2026-12-04T04:00:01Z","providers":{"claude":{"windows":[{"used_percentage":42.0,"resets_at":"2026-12-04T04:00:06Z"}]}}}"#;
        let body_b = br#"{"backends":[],"limit_events":[],"observed_at":"2026-12-04T04:00:05Z","providers":{"claude":{"windows":[{"used_percentage":42.0,"resets_at":"2026-12-04T04:00:06Z"}]}}}"#;
        let body_changed = br#"{"backends":[],"limit_events":[],"observed_at":"2026-12-04T04:00:05Z","providers":{"claude":{"windows":[{"used_percentage":50.0,"resets_at":"2026-12-04T04:00:06Z"}]}}}"#;
        let tag_a = tag_ignoring_json_fields(&caller, body_a, &[b"\"observed_at\":"]);
        let tag_b = tag_ignoring_json_fields(&caller, body_b, &[b"\"observed_at\":"]);
        let tag_changed = tag_ignoring_json_fields(&caller, body_changed, &[b"\"observed_at\":"]);
        assert_eq!(tag_a, tag_b);
        assert_ne!(tag_a, tag_changed);

        assert!(has_empty_limit_events(body_a));
        assert!(!has_empty_limit_events(
            br#"{"limit_events":[{"kind":"unknown"}]}"#
        ));

        let now_ms = clarp_kernel::quota::from_text("2026-12-04T04:00:01Z").unwrap();
        assert_eq!(backend_usage_ttl_ms(body_a, now_ms), 5_000);
        // Past reset_at does not clamp TTL to 0.
        let past_ms = clarp_kernel::quota::from_text("2026-12-04T04:00:10Z").unwrap();
        assert_eq!(backend_usage_ttl_ms(body_a, past_ms), BACKEND_USAGE_TTL_MS);
    }

    #[test]
    fn hot_route_cache_replaces_same_slot_and_enforces_byte_budget() {
        let cache = SnapshotCache::default();
        let dir = Arc::new(Directory::default());
        let quota = Arc::new(crate::quota::Rows::unasked());
        let make = |kind: HotRouteKind, query: &str, bytes: usize, tag: &str| CachedHotRoute {
            key: HotRouteKey {
                kind,
                query: query.to_owned(),
                accounts: false,
                mutation_epoch: 0,
                directory_epoch: 0,
                seats_told: false,
                models_generation: 0,
                usage_epoch: 0,
                kept_epoch: 0,
                stamps: Vec::new(),
            },
            limits_version: 2,
            quota_content_epoch: 1,
            from_disk: false,
            directory: Arc::downgrade(&dir),
            availability_quota: Arc::downgrade(&quota),
            etag: tag.to_owned(),
            exact_digest: crate::tagged::ExactDigest([0u8; 16]),
            body: axum::body::Bytes::from(vec![b'x'; bytes]),
            cached_at_ms: 1000,
            ttl_ms: MODEL_OPTIONS_TTL_MS,
        };
        store_hot_route(&cache, make(HotRouteKind::ModelOptions, "", 2 << 20, "t1"));
        // Replacing same (kind, query, accounts) overwrites in place.
        store_hot_route(&cache, make(HotRouteKind::ModelOptions, "", 2 << 20, "t2"));
        assert_eq!(cache.hot_routes.lock().unwrap().len(), 1);
        assert_eq!(cache.hot_routes.lock().unwrap()[0].etag, "t2");
        // Adding 3 MiB evicts the 2 MiB entry to stay under 4 MiB total.
        store_hot_route(
            &cache,
            make(HotRouteKind::HarnessProviders, "", 3 << 20, "t3"),
        );
        let entries = cache.hot_routes.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].etag, "t3");
    }

    #[test]
    fn model_options_disk_cache_roundtrips_and_rejects_mismatched_stamps_or_contract() {
        let dir = std::env::temp_dir().join(format!(
            "clarp-model-options-disk-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(MODEL_OPTIONS_DISK_CACHE_FILE);
        let sig = model_options_disk_sig(&[]);
        let record = PersistedModelOptions {
            schema_version: MODEL_OPTIONS_DISK_SCHEMA,
            host_contract: HOST_CONTRACT,
            deployed_version: "v-test".to_owned(),
            seats_told: true,
            keeps_sign_in: false,
            stamps_sig: sig.clone(),
            saved_at_ms: 1_700_000_000_000,
            body_json: r#"{"providers":{"claude":{"installed":true}}}"#.to_owned(),
        };
        write_model_options_disk(&path, &record);
        let loaded = read_model_options_disk(&path, HOST_CONTRACT, "v-test", true, false, &sig);
        assert_eq!(
            loaded,
            Some((
                axum::body::Bytes::from_static(br#"{"providers":{"claude":{"installed":true}}}"#),
                1_700_000_000_000,
            ))
        );
        // Any mismatch in contract, version, seats, keeps_sign_in, or stamps rejects cleanly.
        assert_eq!(
            read_model_options_disk(&path, HOST_CONTRACT + 1, "v-test", true, false, &sig),
            None
        );
        assert_eq!(
            read_model_options_disk(&path, HOST_CONTRACT, "v-other", true, false, &sig),
            None
        );
        assert_eq!(
            read_model_options_disk(&path, HOST_CONTRACT, "v-test", false, false, &sig),
            None
        );
        assert_eq!(
            read_model_options_disk(&path, HOST_CONTRACT, "v-test", true, true, &sig),
            None
        );
        assert_eq!(
            read_model_options_disk(&path, HOST_CONTRACT, "v-test", true, false, "bad-sig"),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scoped_snapshot_cache_isolates_callers_and_enforces_byte_budget() {
        let cache = SnapshotCache::default();
        let dir = Arc::new(Directory::default());
        let quota = Arc::new(crate::quota::Rows::unasked());
        let make = |caller: crate::tagged::Caller, bytes: usize, tag: &str| ScopedCachedSnapshot {
            caller,
            key: SnapshotCacheKey {
                without_archived: false,
                limited: false,
                directory_epoch: 1,
                computer_jobs_epoch: 0,
                janitors_kept_epoch: 0,
                quota_epoch: 1,
                seats_told: false,
                teams_version: 0,
                calls_hash: 0,
                owners_stamp: None,
                forks_stamp: None,
                mcp_servers: Arc::new(Vec::new()),
                quota_auth_stamps: Vec::new(),
                faces_stamps: (None, None),
                voice_names_sig: None,
                ears_profile: (String::new(), String::new(), String::new()),
            },
            directory: Arc::downgrade(&dir),
            availability_quota: Arc::downgrade(&quota),
            cartesia_voices: None,
            views: Vec::new(),
            alive_hash: 0,
            etag: tag.to_owned(),
            exact_digest: crate::tagged::ExactDigest([0u8; 16]),
            body: axum::body::Bytes::from(vec![b'x'; bytes]),
            cached_at_ms: 1000,
            ttl_ms: SNAPSHOT_TTL_QUIET_MS,
        };
        let agent_a = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Agent {
                agent_id: "a1".into(),
                kind: "claude".into(),
                home: "/tmp/a".into(),
                provider: "p1".into(),
            },
            limited: false,
        };
        let agent_b = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Agent {
                agent_id: "a2".into(),
                kind: "claude".into(),
                home: "/tmp/b".into(),
                provider: "p2".into(),
            },
            limited: false,
        };
        let unknown = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Unknown,
            limited: false,
        };
        store_scoped_snapshot(&cache, make(agent_a.clone(), 2 << 20, "tag-a"));
        store_scoped_snapshot(&cache, make(agent_b.clone(), 2 << 20, "tag-b"));
        {
            let entries = cache.scoped_snapshots.lock().unwrap();
            assert_eq!(entries.len(), 2);
            assert!(
                entries
                    .iter()
                    .any(|e| e.caller == agent_a && e.etag == "tag-a")
            );
            assert!(
                entries
                    .iter()
                    .any(|e| e.caller == agent_b && e.etag == "tag-b")
            );
            assert!(!entries.iter().any(|e| e.caller == unknown));
        }
        // Adding a 3 MiB entry evicts older entries to stay under 4 MiB total budget.
        store_scoped_snapshot(&cache, make(unknown.clone(), 3 << 20, "tag-u"));
        let entries = cache.scoped_snapshots.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].caller, unknown);
        assert_eq!(entries[0].etag, "tag-u");
    }

    #[tokio::test]
    async fn catch_up_skips_excluded_module_events_while_keeping_core_events() {
        let event = |id: u64, json: Value| Arc::new(Published::from_value(id, 0, &json));
        let missed = vec![
            event(10, json!({"type": "audio", "name": "c.mp3"})),
            event(
                11,
                json!({"type": "agent-roster", "kind": "janitor-changed"}),
            ),
            event(12, json!({"type": "team-updated", "team_id": "t1"})),
            event(13, json!({"type": "transcript-updated", "session": "s1"})),
            event(14, json!({"type": "artifact-updated", "artifact_id": "a1"})),
        ];
        let filter = crate::hub::ModuleFilter::from_host_and_query(
            &crate::modules::ModulesConfig::full(),
            Some("voice,janitors,teams"),
        );
        let mut frames = catch_up(missed, false, &|p: &Published| filter.allows(p.module));
        let hidden = |_: Arc<Published>| async { false };
        let mut out = Vec::new();
        while let Some(frame) = next_frame(&mut frames, hidden).await {
            out.push(String::from_utf8(frame.to_vec()).unwrap());
        }
        assert!(out[0].contains("\"resync\":true") && out[0].contains("\"skipped\":3"));
        assert!(
            out.iter()
                .any(|f| f.contains("transcript-updated") && f.contains("id: 13"))
        );
        assert!(
            out.iter()
                .any(|f| f.contains("artifact-updated") && f.contains("id: 14"))
        );
        assert!(!out.iter().any(|f| f.contains("\"type\":\"audio\"")));
        assert!(!out.iter().any(|f| f.contains("janitor-changed")));
        assert!(!out.iter().any(|f| f.contains("team-updated")));
    }

    #[tokio::test]
    async fn live_events_stream_filters_excluded_modules_and_preserves_last_event_id_and_core() {
        use futures_util::StreamExt;

        async fn next(body: &mut axum::body::BodyDataStream) -> Option<String> {
            tokio::time::timeout(Duration::from_secs(5), body.next())
                .await
                .expect("the stream says something within 5 s")
                .map(|part| String::from_utf8(part.unwrap().to_vec()).unwrap())
        }

        let place = crate::unkept::at_the_port::place("sse-module-filter");
        let app = place.app().await;
        let query = EventsQuery {
            last_event_id: None,
            live: None,
            rows: None,
            rows_automated: None,
            rows_coordination: None,
            compact: Some("1".to_string()),
            live_change: None,
            chat_previews: None,
            visible: None,
            exclude_modules: Some(
                "teams,stories,dashboards,intentions,calls,voice,janitors".into(),
            ),
        };
        let answer = events(
            State(app.clone()),
            Extension(Principal::Administrator),
            None,
            HeaderMap::new(),
            Query(query),
        )
        .await
        .into_response();
        let mut body = answer.into_body().into_data_stream();
        // Initial agent-roster frame still arrives cleanly.
        let initial = next(&mut body).await.unwrap();
        assert!(initial.contains("agent-roster"), "{initial}");

        let now = app.clock.now_ms();
        // Publish suppressed optional-module events followed by core events.
        let _e1 = app
            .hub
            .publish(json!({ "type": "team-updated", "team_id": "t1" }), now);
        let _e2 = app
            .hub
            .publish(json!({ "type": "story-published", "id": "s1" }), now + 1);
        let _e3 = app
            .hub
            .publish(json!({ "type": "dashboard-updated", "id": "d1" }), now + 2);
        let _e4 = app
            .hub
            .publish(json!({ "type": "intention-updated", "id": "i1" }), now + 3);
        let _e5 = app
            .hub
            .publish(json!({ "type": "audio", "name": "clip.mp3" }), now + 4);
        let _e6 = app.hub.publish(
            json!({ "type": "agent-roster", "kind": "janitor-changed" }),
            now + 5,
        );
        let core_id = app.hub.publish(
            json!({ "type": "transcript-updated", "session": "alpha", "head_revision": 3 }),
            now + 6,
        );
        let artifact_id = app.hub.publish(
            json!({ "type": "artifact-updated", "session": "alpha", "artifact_id": "art-1" }),
            now + 7,
        );

        let first_live = next(&mut body).await.unwrap();
        assert!(
            first_live.contains("transcript-updated")
                && first_live.contains(&format!("id: {core_id}")),
            "suppressed optional-module events must be skipped before core event: {first_live}"
        );
        let second_live = next(&mut body).await.unwrap();
        assert!(
            second_live.contains("artifact-updated")
                && second_live.contains(&format!("id: {artifact_id}")),
            "core artifact-updated event must pass with intact Last-Event-ID: {second_live}"
        );
    }
}
