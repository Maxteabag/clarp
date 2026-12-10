//! What a Host is told when it starts.
//!
//! Every part that has more than one implementation is chosen here by name: the engine that
//! stores the logs, the compressor, the store of the files agents publish, the way shims are
//! started. Changing one is a restart with a different word, not a change of code.

use std::{fmt, net::SocketAddr};

use clarp_kernel::address::Local;
use std::path::PathBuf;

#[derive(Clone, PartialEq, Eq)]
struct AdministratorAliases(Vec<String>);

impl fmt::Debug for AdministratorAliases {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Where the Host keeps what it must not lose: `fleet.db` and `agents/`.
    pub data_dir: PathBuf,
    /// Where the shims' sockets are.
    pub run_dir: PathBuf,
    pub listen: SocketAddr,
    /// The engine for the agents' logs and the fleet's tables: `sqlite` or `memory`.
    pub engine: String,
    /// The compressor new log items are written with: `zstd` or `none`.
    pub codec: String,
    /// The store of the files agents publish: `files` (under `media/` in the data directory)
    /// or `memory`. Unless it is named, it goes with the engine: what keeps its logs in memory
    /// keeps its files there too.
    pub blobs: String,
    /// How a shim is started: `direct`, or `systemd` for a scope of its own.
    pub launcher: String,
    pub shim: PathBuf,
    /// The administrator's token. Empty: every request is accepted.
    pub auth_token: String,
    auth_token_aliases: AdministratorAliases,
    /// The web app origins allowed to read the Host identity and roster.
    pub(crate) web_read_origins: std::collections::BTreeSet<String>,
    /// The Host's name, as the apps show it.
    pub name: String,
    /// Where a new agent works when nobody says.
    pub default_cwd: PathBuf,
    pub keep_spools: bool,
    /// `[mcp] strict` in the owner's file. Defaults to Claude receiving only selected servers.
    pub(crate) mcp_strict: bool,
    /// Whether a turn whose account is out waits for one: `none`, or `follow` beside a Host
    /// that puts another login in place.
    pub accounts: clarp_kernel::recovery::Accounts,
    /// The owner's tool that knows the seats of the machine's accounts (Hotseat): a
    /// program's name or its path. Empty: this Host was told none, reads no seat, and says
    /// that the tool is not installed.
    pub seats_tool: String,
    /// The tree of skills this Host's release ships (`--skills`, written by the install tool:
    /// `<share>/releases/<commit>/skills`, with its `manifest.json`). Absent: this Host keeps
    /// no skills. It keeps them only with `--accounts select`: the tools' skill folders are the
    /// machine's, and one Host keeps a machine's tools.
    pub skills: Option<PathBuf>,
    /// The folder of the releases of the Host that kept this machine's tools before
    /// (`--skills-other-releases`): a link it left into one of them is Clarp's own, outdated.
    pub skills_other_releases: Option<PathBuf>,
    /// That Host's record of explicit skill opt-outs (`--skills-chosen-before`, its
    /// `install.json`): read once, at the first start that keeps the tools, and never written.
    pub skills_chosen_before: Option<PathBuf>,
    pub ask_usage: bool,
    /// Whether a contact nobody gave a picture is drawn one by the provider of pictures
    /// (`--contact-pictures`, which the install tool writes where its own word of that name is
    /// given). Absent: never; nothing of it runs. It spends, so it is this Host's own word, not
    /// a key of the owner's file, which the Python Host reads as on where it is absent.
    pub contact_pictures: bool,
    /// A stand-in for the provider of pictures on this machine (`CLARP_PICTURE_ENDPOINT`), as a
    /// test gives it. Empty: OpenAI's own.
    pub picture_endpoint: String,
    pub usage_loopback: Option<std::net::SocketAddr>,
    /// How often the logins of the agents' tools are looked at, where turns wait for an
    /// account.
    pub logins_checked_every_ms: u64,
    /// A file whose presence says that this machine has no network (`--network-down-file`),
    /// in place of a check of the network: what a test holds. Absent: the network is checked.
    pub network_down_file: Option<PathBuf>,
    /// The lanes' limits where the owner's config sets none (`--lane-limits-default auto|fixed`):
    /// auto unless said; a test's Host runs fixed, so its lanes do not follow the test machine's
    /// free memory (issue 792).
    pub lane_limits_default: Option<String>,
    /// Whether idle lanes are shed on the kernel's memory pressure (`--no-lane-pressure` turns it
    /// off: a test's Host, so the test machine's pressure never ends a test's lane).
    pub lane_pressure: bool,
    /// How often an agent with running background jobs looks whether somebody still runs them.
    pub jobs_checked_every_ms: u64,
    pub stalled_turn_ms: i64,
    /// How often the schedules are looked at for what is due.
    pub schedules_checked_every_ms: u64,
    /// How often the heartbeat looks which agent is due.
    pub heartbeats_checked_every_ms: u64,
    /// How often the janitors' runner looks at what is due and at the runs that are out.
    pub janitors_checked_every_ms: u64,
    /// How often the Goal keeper looks at the open goals for what is due.
    pub goals_kept_every_ms: u64,
    /// How often the fleet looks after the helpers nobody speaks of any more.
    pub helpers_checked_every_ms: u64,
    /// How long a helper that is working may sit idle before it counts as having reported.
    /// Nothing turns the rule off.
    pub helper_idle_after_ms: i64,
    /// How long a helper that is done stays in the list before it is put away.
    pub helper_archive_grace_ms: i64,
    /// How long an idle agent's own label stands before it is taken back. Nothing turns the
    /// rule off.
    pub status_ttl_ms: i64,
    /// How long the Oracle's second voice (Gemini Live) is passed over after it failed: ten
    /// minutes, as on the Python Host (`oracle_gemini_live.FAILURE_HOLD_SECONDS`).
    pub second_voice_hold_ms: u64,
    /// How long a phone in a live call may give no sign of life before the call is over:
    /// thirty seconds, as on the Python Host.
    pub phone_idle_ms: u64,
    /// How long the model of the explainer of tools is given for one batch: 45 seconds.
    pub explain_within_ms: u64,
    /// What an installer stamped this installation with: the content of `DEPLOYED_VERSION` in
    /// the data directory. Empty for a Host that was not installed by one.
    pub deployed_version: String,
    /// The relay that carries pushes to phones, by its address. Empty: nothing is pushed.
    /// A Host that is started bare speaks to nobody outside; an installation names its relay.
    pub push_relay: String,
    /// This Host's own credential at the relay, for phones that gave it no grant of their
    /// own. Empty: only phones with a grant are reached.
    pub push_credential: String,
    /// The interpreter that runs the worker of the Host's own engine that listens: a Python
    /// that has `faster-whisper`. Empty: this Host has no engine of its own.
    pub whisper_python: String,
    /// The worker's script. Unless it is named: `whisper-worker.py` in `libexec` beside the
    /// directory the Host's program is in, where an installation puts it.
    pub whisper_worker: PathBuf,
    /// The model the Host's own engine runs, as the apps name it (`small.en`).
    pub whisper_model: String,
    /// What the worker loads for it: the same name, or a directory that holds the model.
    pub whisper_source: String,
    /// How the model's numbers are kept in memory (`int8`).
    pub whisper_compute: String,
    /// The language that is spoken to this Host's agents (`en`). Empty: the engines find it.
    pub speech_language: String,
    /// A file of the Python Host's kind in which the keys of engines reached over the
    /// network are looked up when a clip is to be heard. Nothing of it is copied.
    pub speech_keys: Option<PathBuf>,
    /// The file in which the owner names his key at the push service (`--push-keys`), which
    /// lets this Host push a ring to a phone as an incoming call. It is a word of its own:
    /// the file of the keys of speech is read by a Host that is only being tried too, and
    /// that Host is not to push with its owner's key because the file happens to name it.
    pub push_keys: Option<PathBuf>,
    /// The file of the Hosts this one is paired with (`--peers`), which the installer names
    /// for the installed Host. `None`: it has no peers. A Host started by hand for a test
    /// once read the installed Host's file by itself and listed the agents of the real peer
    /// Hosts (23 Nov 2026, issue 741): a Host knows peers only where it is told the file.
    pub peers: Option<PathBuf>,
    /// The folder of the installed Host's configuration (`--config`, which the installer
    /// names): its `config.toml`, read for the owner's settings and written by the apps'
    /// settings. `None`: it reads none, every such setting is its default, and no account
    /// reset command ever runs. A Host started by hand for a test once read the installed
    /// Host's folder by itself (issue 780).
    pub config_dir: Option<PathBuf>,
    /// The directory that holds the pictures this Host ships for its agents (`avatars/` in
    /// it). `None`: it ships none, and its agents are shown without a face.
    pub static_dir: Option<PathBuf>,
    /// The engine that hears a clip nobody named one for: `local`, or a cloud engine's name.
    pub transcription_engine: String,
    /// Another address for ElevenLabs Scribe: a stand-in on this machine. Empty: the real one.
    pub scribe_endpoint: String,
    pub judge_endpoint: String,
    /// The same for Deepgram's engine that hears clips, and for its engine that finds the
    /// ends of turns on a stream of speech, which is a socket on this machine.
    pub nova_endpoint: String,
    pub flux_endpoint: String,
    /// The same for the voice of a ring held as a live voice call, which is a socket too.
    pub live_endpoint: String,
    pub gemini_live_endpoint: String,
    /// A loopback stand-in for both Eleven Realtime credential minting and its socket.
    pub eleven_realtime_endpoint: String,
    /// Where the router of the Oracle's calls is asked, in a test: an address on this machine.
    pub router_endpoint: String,
    /// The same for the engines that speak.
    pub cartesia_endpoint: String,
    pub deepgram_voice_endpoint: String,
    pub eleven_voice_endpoint: String,
    pub google_voice_endpoint: String,
    pub ink_endpoint: String,
    /// A stand-in for the push service on this machine, for a test (`CLARP_APNS_ENDPOINT`).
    /// Empty: the push service itself.
    pub apns_endpoint: String,
    pub fcm_endpoint: Option<String>,
    pub gemini_endpoint: String,
    /// And for Google's engine that listens: where a token is bought, and where speech is
    /// asked.
    pub google_token_endpoint: String,
    pub google_speech_endpoint: String,
    /// A stand-in for the program that decodes a clip for that engine. Empty: `ffmpeg`.
    pub chirp_decoder: String,
    /// A file of the Python Host's kind that says whether this Host is reached through the
    /// connection relay (`[network] relay_enabled`); the relay's name for the Host and its
    /// key are beside it, in `relay.json`. `None`: this Host dials no relay. It is its own
    /// word and nothing else's: a Host that reads the owner's keys from the Python Host's
    /// file does not thereby take that Host's name at the relay.
    pub relay_config: Option<PathBuf>,
    /// Files beside the credentials of former names served by this Host.
    pub relay_also: Vec<PathBuf>,
    /// A stand-in for the relay, on this machine. Empty: the relay the settings name.
    pub relay_stand_in: String,
    /// The model of GPT-Live this Host runs, as the owner named it in his file (`[openai]
    /// live_model`, read once, here): one of `live_call::LIVE_MODELS`, else the default.
    pub live_model: &'static str,
    /// From which client contract, by the client's exact name, an agent's live call runs on
    /// that model: `live_call::AGENT_LIVE_MODEL_MIN_CLIENT`, overridden by name by the owner's
    /// file (`[openai] live_model_min_client`, a table of name and contract, read once here).
    pub live_model_min_client: Vec<(String, i64)>,
    /// No agent of this Host is woken by a heartbeat, whatever its own switch says, and a
    /// heartbeat sent from outside is refused (`CLARP_HEARTBEATS_DISABLED`, as on the
    /// Python Host).
    pub heartbeats_disabled: bool,
    /// Whether the out-of-band intentions observer automatically captures committed human prompts
    /// into `intentions/items.json` (`--intentions-auto-capture`, `CLARP_INTENTIONS_AUTO_CAPTURE`,
    /// or `[intentions] auto_capture = true` in `config.toml`). Defaults to `false`.
    pub intentions_auto_capture: bool,
    /// Enabled Host product modules and optional subsystem switches (`--modules-preset`,
    /// `CLARP_MODULES_*`, or `[modules]` in `config.toml`). Defaults to `Preset::Full` when
    /// omitted for backward compatibility.
    pub modules: crate::modules::ModulesConfig,
    /// Optional self-hosted `pod-org-host` URL (`--org <URL>` or `POD_ORG_URL`).
    pub org_url: Option<String>,
}

/// The products' own times, which a test may make shorter: the hold of the Oracle's second
/// voice after it failed, how long a silent phone keeps a live call, and how long the
/// explainer's model is given.
pub const SECOND_VOICE_HOLD_MS: u64 = (clarp_kernel::oracle::gemini::HOLD_SECONDS * 1000.) as u64;
pub const PHONE_IDLE_MS: u64 = (clarp_kernel::live_session::PHONE_IDLE_S * 1000.) as u64;
pub const EXPLAIN_WITHIN_MS: u64 = 45_000;

pub const USAGE: &str = "usage: clarp-host [--data DIR] [--run DIR] [--listen ADDR:PORT] \
[--engine sqlite|memory] [--codec zstd|none] [--blobs files|memory] \
[--launcher direct|systemd] [--shim PATH] \
[--name NAME] [--cwd DIR] [--keep-spools] [--jobs-checked-every-ms N] [--push-relay URL] \
[--schedules-checked-every-ms N] [--heartbeats-checked-every-ms N] \
[--janitors-checked-every-ms N] [--goals-kept-every-ms N] \
[--accounts none|follow|select] [--seats-tool PROGRAM] \
[--skills DIR] [--skills-other-releases DIR] [--skills-chosen-before FILE] [--ask-usage] [--contact-pictures] [--logins-checked-every-ms N] [--network-down-file FILE] [--lane-limits-default auto|fixed] [--no-lane-pressure] \
[--helpers-checked-every-ms N] [--helper-idle-after-ms N] [--helper-archive-grace-ms N] \
[--second-voice-hold-ms N] [--phone-idle-ms N] [--explain-within-ms N] \
[--whisper-python PATH] [--whisper-worker PATH] [--whisper-model NAME] [--whisper-source NAME|DIR] \
[--whisper-compute KIND] [--speech-language CODE] [--speech-keys FILE] [--transcription-engine NAME]
[--push-keys FILE] [--peers FILE] [--config DIR] [--intentions-auto-capture] [--modules-preset standard|minimal|full] [--org URL]
[--static DIR] [--relay-config FILE] [--relay-also FILE ...]
The administrator's token is read from CLARP_HOST_TOKEN. Additional administrator tokens can
be listed in CLARP_HOST_TOKEN_ALIASES, separated by commas. The tools use the primary token
to derive their own credential. This Host's push relay credential is read from CLARP_PUSH_CREDENTIAL. The key of an engine that listens
over the network is looked up in the file --speech-keys names, then in ELEVEN_API_KEY. A ring is
pushed to a phone as an incoming call only where --push-keys names the file that has the owner's
key at the push service ([apns] key_path, key_id, team_id). The Hosts this one is paired with
are read from and written to the file --peers names; a Host started without it has no peers.
The owner's settings are read from config.toml in the folder --config names; a Host started
without it takes every such setting's default and runs no account reset command.
CLARP_HEARTBEATS_DISABLED=1 turns the heartbeat of every agent off.
CLARP_INTENTIONS_AUTO_CAPTURE=1 (or [intentions] auto_capture = true in config.toml) enables the out-of-band intentions observer.
CLARP_MODULES_PRESET=standard|minimal|full (or [modules] preset/enable/disable/search in config.toml) configures enabled Host modules.";

mod paths;
pub use paths::{directories, home, requested_working_dir, stand_in, typed_path, working_dir, name_config_dir};
pub(crate) use paths::{CONFIG_FILE, host_config_file};
use paths::{intentions_auto_capture_in, live_model_min_client_of, live_model_of, parse_bool_env};

impl Config {
    pub(crate) fn administrator_aliases(&self) -> &[String] {
        &self.auth_token_aliases.0
    }

    /// Reads the configuration from the command line and the environment.
    pub fn from_args(mut args: impl Iterator<Item = String>) -> Result<Self, String> {
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .map_or_else(|| home().join(".local/share"), PathBuf::from);
        let mut data_dir = data_home.join("clarp-host");
        let mut run_dir = None;
        let mut listen = "127.0.0.1:7690".to_string();
        let mut engine = "sqlite".to_string();
        let mut codec = "zstd".to_string();
        let mut blobs = None;
        let mut launcher = "direct".to_string();
        let mut shim = None;
        // A Host is called what its machine is called, unless it is told otherwise.
        let mut name = std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|name| name.trim().to_string())
            .ok()
            .filter(|name| !name.is_empty())
            .or_else(|| {
                crate::child::command("hostname")
                    .output()
                    .ok()
                    .filter(|out| out.status.success())
                    .and_then(|out| String::from_utf8(out.stdout).ok())
                    .map(|name| name.trim().to_string())
                    .filter(|name| !name.is_empty())
            })
            .unwrap_or_else(|| "Clarp Host".to_string());
        let mut default_cwd = home();
        let mut keep_spools = false;
        let mut ask_usage = false;
        let mut contact_pictures = false;
        let mut intentions_auto_capture_flag = false;
        let mut modules_preset_flag: Option<String> = None;
        let mut accounts = clarp_kernel::recovery::Accounts::None;
        let mut seats_tool = String::new();
        let (mut skills, mut skills_other_releases, mut skills_chosen_before) = (None, None, None);
        let mut logins_checked_every_ms = 5_000;
        let mut network_down_file = None;
        let mut lane_limits_default = None;
        let mut lane_pressure = true;
        let mut jobs_checked_every_ms = 30_000;
        let mut schedules_checked_every_ms = 15_000;
        let mut heartbeats_checked_every_ms = 60_000;
        let mut janitors_checked_every_ms = 2_000;
        let mut goals_kept_every_ms = 15_000;
        let mut helpers_checked_every_ms = 60_000;
        let mut helper_idle_after_ms = clarp_kernel::helpers::IDLE_AFTER_MS;
        let mut status_ttl_ms = clarp_kernel::helpers::STATUS_TTL_MS;
        let mut second_voice_hold_ms = SECOND_VOICE_HOLD_MS;
        let mut phone_idle_ms = PHONE_IDLE_MS;
        let mut explain_within_ms = EXPLAIN_WITHIN_MS;
        let mut helper_archive_grace_ms = clarp_kernel::helpers::DEFAULT_ARCHIVE_GRACE_MS;
        let mut push_relay = String::new();
        let mut whisper_python = String::new();
        let mut whisper_worker = None;
        let mut whisper_model = "small.en".to_string();
        let mut whisper_source = None;
        let mut whisper_compute = "int8".to_string();
        let mut speech_language = "en".to_string();
        let mut speech_keys = None;
        let mut push_keys = None;
        let mut peers = None;
        let mut config_dir: Option<PathBuf> = None;
        let mut static_dir = None;
        let mut relay_config = None;
        let mut relay_also = Vec::new();
        let mut transcription_engine = "local".to_string();
        let mut org_url_flag: Option<String> = None;
        while let Some(arg) = args.next() {
            let mut value = |what: &str| args.next().ok_or(format!("{arg} needs {what}"));
            match arg.as_str() {
                "--data" => data_dir = PathBuf::from(value("a directory")?),
                "--run" => run_dir = Some(PathBuf::from(value("a directory")?)),
                "--listen" => listen = value("an address")?,
                "--engine" => engine = value("a name")?,
                "--codec" => codec = value("a name")?,
                "--blobs" => blobs = Some(value("a name")?),
                "--launcher" => launcher = value("a name")?,
                "--shim" => shim = Some(PathBuf::from(value("a path")?)),
                "--name" => name = value("a name")?,
                "--cwd" => default_cwd = PathBuf::from(value("a directory")?),
                "--keep-spools" => keep_spools = true,
                "--ask-usage" => ask_usage = true,
                "--contact-pictures" => contact_pictures = true,
                "--intentions-auto-capture" => intentions_auto_capture_flag = true,
                "--modules-preset" => {
                    modules_preset_flag = Some(value("standard, minimal or full")?)
                }
                "--accounts" => {
                    let named = value("none or follow")?;
                    accounts = clarp_kernel::recovery::Accounts::by_name(&named)
                        .ok_or(format!("--accounts {named}: none, follow or select"))?;
                }
                "--seats-tool" => seats_tool = value("a program")?,
                "--skills" => skills = Some(PathBuf::from(value("a directory")?)),
                "--skills-other-releases" => {
                    skills_other_releases = Some(PathBuf::from(value("a directory")?));
                }
                "--skills-chosen-before" => {
                    skills_chosen_before = Some(PathBuf::from(value("a file")?));
                }
                "--push-relay" => {
                    push_relay = value("an address")?.trim_end_matches('/').to_string();
                    // What a phone is told goes over TLS, or stays on this machine.
                    let local = ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"];
                    let safe = push_relay.starts_with("https://")
                        || local.iter().any(|begin| push_relay.starts_with(begin));
                    if !safe {
                        return Err(format!("--push-relay {push_relay}: an https address"));
                    }
                }
                "--network-down-file" => {
                    network_down_file = Some(PathBuf::from(value("a file")?));
                }
                "--lane-limits-default" => {
                    let named = value("auto or fixed")?;
                    if crate::lane::Mode::named(&named).is_none() {
                        return Err(format!(
                            "--lane-limits-default takes auto or fixed, not {named}"
                        ));
                    }
                    lane_limits_default = Some(named);
                }
                "--no-lane-pressure" => lane_pressure = false,
                "--logins-checked-every-ms" => {
                    logins_checked_every_ms = value("a number of milliseconds")?
                        .parse()
                        .map_err(|_| "--logins-checked-every-ms needs a number".to_string())?;
                }
                "--jobs-checked-every-ms" => {
                    jobs_checked_every_ms = value("a number of milliseconds")?
                        .parse()
                        .map_err(|_| "--jobs-checked-every-ms needs a number".to_string())?;
                }
                "--schedules-checked-every-ms" => {
                    schedules_checked_every_ms = value("a number of milliseconds")?
                        .parse()
                        .map_err(|_| "--schedules-checked-every-ms needs a number".to_string())?;
                }
                "--heartbeats-checked-every-ms" => {
                    heartbeats_checked_every_ms = value("a number of milliseconds")?
                        .parse()
                        .map_err(|_| "--heartbeats-checked-every-ms needs a number".to_string())?;
                }
                "--janitors-checked-every-ms" => {
                    janitors_checked_every_ms = value("a number of milliseconds")?
                        .parse()
                        .map_err(|_| "--janitors-checked-every-ms needs a number".to_string())?;
                }
                "--goals-kept-every-ms" => {
                    goals_kept_every_ms = value("a number of milliseconds")?
                        .parse()
                        .map_err(|_| "--goals-kept-every-ms needs a number".to_string())?;
                }
                "--helpers-checked-every-ms" => {
                    helpers_checked_every_ms = value("a number of milliseconds")?
                        .parse()
                        .map_err(|_| "--helpers-checked-every-ms needs a number".to_string())?;
                }
                "--helper-idle-after-ms" => {
                    helper_idle_after_ms = value("a number of milliseconds")?
                        .parse()
                        .map_err(|_| "--helper-idle-after-ms needs a number".to_string())?;
                }
                "--second-voice-hold-ms" => {
                    second_voice_hold_ms = value("a number of milliseconds")?
                        .parse()
                        .map_err(|_| "--second-voice-hold-ms needs a number".to_string())?;
                }
                "--phone-idle-ms" => {
                    phone_idle_ms = value("a number of milliseconds")?
                        .parse()
                        .map_err(|_| "--phone-idle-ms needs a number".to_string())?;
                }
                "--explain-within-ms" => {
                    explain_within_ms = value("a number of milliseconds")?
                        .parse()
                        .map_err(|_| "--explain-within-ms needs a number".to_string())?;
                }
                "--status-ttl-ms" => {
                    status_ttl_ms = value("a number of milliseconds")?
                        .parse()
                        .map_err(|_| "--status-ttl-ms needs a number".to_string())?;
                }
                "--helper-archive-grace-ms" => {
                    helper_archive_grace_ms = value("a number of milliseconds")?
                        .parse()
                        .map_err(|_| "--helper-archive-grace-ms needs a number".to_string())?;
                }
                "--whisper-python" => whisper_python = value("a path")?,
                "--whisper-worker" => whisper_worker = Some(PathBuf::from(value("a path")?)),
                "--whisper-model" => whisper_model = value("a name")?,
                "--whisper-source" => whisper_source = Some(value("a name or a directory")?),
                "--whisper-compute" => whisper_compute = value("a kind")?,
                "--speech-language" => speech_language = value("a language")?,
                "--speech-keys" => speech_keys = Some(PathBuf::from(value("a file")?)),
                "--push-keys" => push_keys = Some(PathBuf::from(value("a file")?)),
                "--peers" => peers = Some(PathBuf::from(value("a file")?)),
                "--config" => config_dir = Some(PathBuf::from(value("a directory")?)),
                "--static" => static_dir = Some(PathBuf::from(value("a directory")?)),
                "--relay-config" => relay_config = Some(PathBuf::from(value("a file")?)),
                "--relay-also" => relay_also.push(PathBuf::from(value("a file")?)),
                "--transcription-engine" => transcription_engine = value("a name")?,
                "--org" => org_url_flag = Some(value("an org server URL")?),
                other => return Err(format!("unknown argument {other}")),
            }
        }
        let run_dir = run_dir.unwrap_or_else(|| match std::env::var_os("XDG_RUNTIME_DIR") {
            Some(runtime) => PathBuf::from(runtime).join("clarp-host"),
            None => data_dir.join("run"),
        });
        // The shim is installed beside the Host.
        let shim = shim.unwrap_or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join("clarp-shim")))
                .unwrap_or_else(|| PathBuf::from("clarp-shim"))
        });
        // The worker of the Host's own engine is installed in `libexec`, one directory up.
        let whisper_worker = whisper_worker.unwrap_or_else(|| {
            let beside = std::env::current_exe().ok().and_then(|exe| {
                let installed = exe.parent()?.parent()?;
                Some(installed.join("libexec").join("whisper-worker.py"))
            });
            beside.unwrap_or_else(|| PathBuf::from("whisper-worker.py"))
        });
        // A stand-in for a provider or an engine is on this machine, or it is none: one rule for
        // every one of them ([`stand_in`]).
        let here = |variable: &str, rule: Local| {
            stand_in(variable, &std::env::var(variable).unwrap_or_default(), rule)
        };
        let web = |variable: &str| here(variable, Local::WEB);
        let judge_endpoint = web("CLARP_JUDGE_ENDPOINT")?;
        let scribe_endpoint = web("CLARP_SCRIBE_ENDPOINT")?;
        let deepgram_voice_endpoint = web("CLARP_DEEPGRAM_VOICE_ENDPOINT")?;
        let ink_endpoint = web("CLARP_INK_ENDPOINT")?;
        let google_voice_endpoint = web("CLARP_GOOGLE_VOICE_ENDPOINT")?;
        let eleven_voice_endpoint = web("CLARP_ELEVEN_VOICE_ENDPOINT")?;
        let nova_endpoint = web("CLARP_NOVA_ENDPOINT")?;
        let picture_endpoint = web("CLARP_PICTURE_ENDPOINT")?;
        // The engine of a stream is reached by a socket: its stand-in is one on this machine.
        let flux_endpoint = here("CLARP_FLUX_ENDPOINT", Local::SOCKET)?;
        let live_endpoint = here("CLARP_LIVE_ENDPOINT", Local::SOCKET)?;
        let gemini_live_endpoint = here(
            "CLARP_GEMINI_LIVE_ENDPOINT",
            Local {
                query: false,
                ..Local::SOCKET
            },
        )?;
        let eleven_realtime_endpoint = here(
            "CLARP_ELEVEN_REALTIME_ENDPOINT",
            Local {
                path: false,
                query: false,
                ..Local::WEB
            },
        )?;
        let router_endpoint = web("CLARP_ROUTER_ENDPOINT")?;
        let cartesia_endpoint = web("CLARP_CARTESIA_ENDPOINT")?;
        let apns_endpoint = web("CLARP_APNS_ENDPOINT")?;
        // A single socket replaces both the credential exchange and the messaging: an address
        // without a path of its own.
        let fcm_endpoint = here(
            "CLARP_FCM_ENDPOINT",
            Local {
                path: false,
                ..Local::WEB
            },
        )?;
        let fcm_endpoint = (!fcm_endpoint.is_empty()).then_some(fcm_endpoint);
        let gemini_endpoint = web("CLARP_GEMINI_ENDPOINT")?;
        let google_token_endpoint = web("CLARP_GOOGLE_TOKEN_ENDPOINT")?;
        let google_speech_endpoint = web("CLARP_GOOGLE_SPEECH_ENDPOINT")?;
        // A token of the owner's real account is never handed to a stand-in, and a token a
        // stand-in made up is never sent to Google: both are stood in for, or neither.
        if google_token_endpoint.is_empty() != google_speech_endpoint.is_empty() {
            let both =
                "CLARP_GOOGLE_TOKEN_ENDPOINT and CLARP_GOOGLE_SPEECH_ENDPOINT are given together";
            return Err(both.to_string());
        }
        let chirp_decoder = std::env::var("CLARP_CHIRP_DECODER").unwrap_or_default();
        // A stand-in for the relay is on this machine too: the key a Host dials with goes
        // over TLS, or stays here.
        let relay_stand_in = here("CLARP_RELAY_DIAL", Local::SOCKET)?;
        // The owner's file, read once for what this Host keeps of it.
        let owners = crate::owner::OwnerFile::new(speech_keys.clone()).read_document();
        let host_config_doc = config_dir.as_ref().and_then(|dir| {
            crate::owner::OwnerFile::new(Some(dir.join(CONFIG_FILE))).read_document()
        });
        let intentions_auto_capture = intentions_auto_capture_flag
            || std::env::var("CLARP_INTENTIONS_AUTO_CAPTURE")
                .ok()
                .and_then(|raw| parse_bool_env(&raw))
                .or_else(|| intentions_auto_capture_in(host_config_doc.as_ref()))
                .or_else(|| intentions_auto_capture_in(owners.as_ref()))
                .unwrap_or(false);
        let module_docs: Vec<&toml_edit::DocumentMut> = host_config_doc
            .as_ref()
            .into_iter()
            .chain(owners.as_ref())
            .collect();
        let env_modules_preset = std::env::var("CLARP_MODULES_PRESET").ok();
        let env_modules_enable = std::env::var("CLARP_MODULES_ENABLE").ok();
        let env_modules_disable = std::env::var("CLARP_MODULES_DISABLE").ok();
        let env_modules_search = std::env::var("CLARP_MODULES_SEARCH")
            .ok()
            .and_then(|raw| parse_bool_env(&raw));
        let modules = crate::modules::ModulesConfig::resolve(
            modules_preset_flag.as_deref(),
            env_modules_preset.as_deref(),
            env_modules_enable.as_deref(),
            env_modules_disable.as_deref(),
            env_modules_search,
            &module_docs,
        )?;
        Ok(Self {
            run_dir,
            listen: listen
                .parse()
                .map_err(|error| format!("--listen {listen}: {error}"))?,
            blobs: blobs.unwrap_or_else(|| {
                let with_the_engine = if engine == "memory" {
                    "memory"
                } else {
                    "files"
                };
                with_the_engine.to_string()
            }),
            engine,
            codec,
            launcher,
            shim,
            auth_token: std::env::var("CLARP_HOST_TOKEN").unwrap_or_default(),
            auth_token_aliases: AdministratorAliases(
                std::env::var("CLARP_HOST_TOKEN_ALIASES")
                    .unwrap_or_default()
                    .split(',')
                    .map(str::trim)
                    .filter(|entry| !entry.is_empty())
                    .map(str::to_owned)
                    .collect(),
            ),
            web_read_origins: config_dir
                .as_ref()
                .map_or_else(std::collections::BTreeSet::new, |dir| {
                    crate::cross_origin::read_config(&dir.join(CONFIG_FILE))
                }),
            name,
            default_cwd,
            keep_spools,
            mcp_strict: owners
                .as_ref()
                .and_then(|file| file.get("mcp"))
                .and_then(|table| table.get("strict"))
                .and_then(toml_edit::Item::as_bool)
                .unwrap_or(true),
            accounts,
            ask_usage,
            contact_pictures,
            picture_endpoint,
            usage_loopback: match std::env::var_os("CLARP_USAGE_LOOPBACK") {
                None => None,
                Some(raw) => Some(
                    raw.to_str()
                        .and_then(|s| s.parse::<std::net::SocketAddr>().ok())
                        .filter(|addr| addr.ip().is_loopback())
                        .ok_or("CLARP_USAGE_LOOPBACK must be a numeric loopback socket address")?,
                ),
            },
            seats_tool,
            skills,
            skills_other_releases,
            skills_chosen_before,
            logins_checked_every_ms,
            network_down_file,
            lane_limits_default,
            lane_pressure,
            jobs_checked_every_ms,
            stalled_turn_ms: crate::experience_watch::stalled_after_ms(
                config_dir.as_ref().map(|dir| dir.join(CONFIG_FILE)),
            ),
            schedules_checked_every_ms,
            heartbeats_checked_every_ms,
            janitors_checked_every_ms,
            goals_kept_every_ms,
            helpers_checked_every_ms,
            helper_idle_after_ms,
            helper_archive_grace_ms,
            status_ttl_ms,
            second_voice_hold_ms,
            phone_idle_ms,
            explain_within_ms,
            deployed_version: std::fs::read_to_string(data_dir.join("DEPLOYED_VERSION"))
                .map(|version| version.trim().to_string())
                .unwrap_or_default(),
            data_dir,
            push_relay,
            push_credential: std::env::var("CLARP_PUSH_CREDENTIAL").unwrap_or_default(),
            whisper_source: whisper_source.unwrap_or_else(|| whisper_model.clone()),
            whisper_python,
            whisper_worker,
            whisper_model,
            whisper_compute,
            speech_language,
            live_model: live_model_of(owners.as_ref()),
            live_model_min_client: live_model_min_client_of(owners.as_ref()),
            speech_keys,
            push_keys,
            peers,
            config_dir,
            static_dir,
            transcription_engine,
            scribe_endpoint,
            judge_endpoint,
            nova_endpoint,
            flux_endpoint,
            live_endpoint,
            gemini_live_endpoint,
            eleven_realtime_endpoint,
            router_endpoint,
            cartesia_endpoint,
            deepgram_voice_endpoint,
            eleven_voice_endpoint,
            google_voice_endpoint,
            ink_endpoint,
            apns_endpoint,
            fcm_endpoint,
            gemini_endpoint,
            google_token_endpoint,
            google_speech_endpoint,
            chirp_decoder,
            relay_config,
            relay_also,
            relay_stand_in,
            heartbeats_disabled: {
                let said = std::env::var("CLARP_HEARTBEATS_DISABLED").unwrap_or_default();
                matches!(said.to_lowercase().as_str(), "1" | "true" | "yes")
            },
            intentions_auto_capture,
            modules,
            org_url: {
                let raw = org_url_flag.or_else(|| {
                    std::env::var("POD_ORG_URL")
                        .ok()
                        .filter(|v| !v.trim().is_empty())
                });
                match raw {
                    None => None,
                    Some(url) => {
                        let trimmed = url.trim().trim_end_matches('/').to_string();
                        let local = ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"];
                        let safe = trimmed.starts_with("https://")
                            || local.iter().any(|prefix| trimmed.starts_with(prefix));
                        if !safe {
                            return Err(format!(
                                "--org {trimmed}: must be https:// or a loopback http:// address"
                            ));
                        }
                        Some(trimmed)
                    }
                }
            },
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
