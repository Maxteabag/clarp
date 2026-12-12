use std::sync::{Arc, Mutex};

use axum::Router;
use axum::middleware;
use axum::routing::{get, post};
use clarp_kernel::activity::Leases;
use clarp_kernel::presence::Presence;
use clarp_ports::blobs::Blobs;
use clarp_ports::clock::Clock;

use crate::apps;
use crate::config::Config;
use crate::fleet::{FleetHandle, Member};
use crate::hub::Hub;
use crate::library;
use crate::media;
use crate::peers;
use crate::plans;
use crate::push;
use crate::pusher::Pusher;
use crate::revisions::Revisions;
use crate::roster;

use super::*;

/// Everything a handler can reach.
#[derive(Clone)]
pub struct App {
    pub capture: Arc<crate::diagnostics::Capture>,
    pub client_events: Arc<crate::client_events::Desk>,
    pub controller_actions: Arc<crate::controller_actions::Desk>,
    pub calendar_receipts: Arc<crate::calendar::Receipts>,
    pub oauth_connectors: Arc<std::sync::OnceLock<pod_oauth::Result<pod_oauth::Broker>>>,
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
    /// Per-agent extracted pair-row cache for `GET /agent-conversations`.
    pub pair_cache: Arc<crate::pairs::PairCache>,
    /// Idempotency ledger for retried `/tools/run` write invocations (issue 884).
    pub tool_calls: Arc<crate::tools::CallLedger>,
    /// Active verified `clarp_org` policy bundle (empty in default self-hosted mode).
    pub org: crate::org::OrgState,
}

// ---- the caches of the read routes: `edge/caches/` ----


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
    // Resume unfinished revocations even if the owner never opens Settings again.
    if app.config.data_dir.join("connectors.sqlite").is_file() {
        let _ = crate::oauth_connectors::broker(&app);
    }
    Router::new()
        .route("/server-info", get(server_info))
        .route("/host/start", get(host_start))
        .route("/host/activity", get(crate::org::activity::get))
        .route("/v1/front-desk/{desk_id}/ask", post(crate::org::front_desk::ask))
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
        .merge(crate::search::routes())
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
        .merge(crate::oauth_connectors::routes())
        .merge(crate::personas::routes())
        .merge(crate::portrait_generation::routes())
        .merge(crate::managed_skills::routes())
        .merge(crate::loaded_skills::routes())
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


