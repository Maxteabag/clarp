//! Live and offline agent migration (`clarp-host import`).

use serde_json::{Value, json};

use crate::ids;
use super::{PAGE, exchange, get, import_devices, import_jobs, import_settings, post};

/// Adds to `found` the ids of the published files a text names: in the Markdown that shows
/// an image (`clarp-media://asset/<id>`) and in the address a file is fetched by
/// (`/media/<id>`). In the order they are first named, each once. A path of the machine
/// that merely has `/media/` in it names no file: an id begins with `asset_`.
fn named_in(text: &str, found: &mut Vec<String>) {
    for marker in ["clarp-media://asset/", "/media/"] {
        for after in text.split(marker).skip(1) {
            let plain = |sign: &char| sign.is_ascii_alphanumeric() || *sign == '_' || *sign == '-';
            let id: String = after.chars().take_while(plain).collect();
            if id.starts_with("asset_") && id.len() > 6 && !found.contains(&id) {
                found.push(id);
            }
        }
    }
}

/// A file a move wants: the id it has, and what is known of it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Wanted {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) caption: String,
    pub(super) created_by: String,
    /// Its kind where that is known. Where it is not, the Host it is read from says it.
    pub(super) mime: String,
    pub(super) created_at: Option<i64>,
    /// Named, and not known to be the agent's own.
    pub(super) named_only: bool,
}

/// The files a move wants, each once.
///
/// First the agent's own. Its pictures, as the Host it is on lists them, the oldest first.
/// Then the files its recordings, films and documents in the library are made of: that Host
/// let it make them of its own files only, under the name and the kind the artifact says,
/// so that much is known of them, and the time is the artifact's, which was made right
/// after its file.
///
/// Then whatever else its library, its plans and its conversation name. Such a file may be
/// another agent's, which this agent shows: it comes along, and is not made this agent's.
pub(super) fn wanted(gallery: &[Value], library: &[Value], plans: &[Value], rows: &[Value]) -> Vec<Wanted> {
    let text = |value: &Value| value.as_str().unwrap_or("").to_string();
    let plain = |id: &str| {
        let sign = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-';
        (1..=180).contains(&id.len()) && id.bytes().all(sign)
    };
    let mut wanted: Vec<Wanted> = Vec::new();
    for asset in gallery.iter().rev() {
        let id = text(&asset["asset_id"]);
        if plain(&id) && !wanted.iter().any(|want| want.id == id) {
            wanted.push(Wanted {
                id,
                name: text(&asset["source_name"]),
                caption: text(&asset["caption"]),
                created_by: text(&asset["created_by"]),
                mime: text(&asset["mime_type"]),
                created_at: asset["created_at"].as_i64(),
                named_only: false,
            });
        }
    }
    for artifact in library.iter().map(|entry| &entry["artifact"]) {
        let of_a_file = ["audio", "video", "file"]
            .iter()
            .any(|kind| artifact["type"] == *kind);
        let payload = &artifact["payload"];
        let id = payload["url"]
            .as_str()
            .and_then(|url| url.strip_prefix("/media/"))
            .unwrap_or("");
        if of_a_file && plain(id) && !wanted.iter().any(|want| want.id == id) {
            wanted.push(Wanted {
                id: id.to_string(),
                name: text(&payload["file_name"]),
                mime: text(&payload["mime_type"]),
                created_at: artifact["created_at"].as_i64(),
                ..Wanted::default()
            });
        }
    }
    let mut named: Vec<String> = Vec::new();
    for said in library.iter().chain(plans) {
        named_in(&said.to_string(), &mut named);
    }
    for said in rows.iter().filter_map(|row| row["text"].as_str()) {
        named_in(said, &mut named);
    }
    for id in named {
        if !wanted.iter().any(|want| want.id == id) {
            wanted.push(Wanted {
                id,
                named_only: true,
                ..Wanted::default()
            });
        }
    }
    wanted
}

/// Where a move reads from and where it writes to.
pub(super) struct Way<'a> {
    pub(super) from: &'a str,
    pub(super) source_token: &'a str,
    /// Another Host that is asked for a file the first does not have, and its token.
    pub(super) files_from: Option<(&'a str, &'a str)>,
    pub(super) host: &'a str,
    pub(super) token: &'a str,
    pub(super) session: &'a str,
}

/// How the files of a move fared.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Followed {
    pub(super) arrived: usize,
    /// Of those that arrived, how many the other Host had and the first did not.
    pub(super) elsewhere: usize,
    /// Named, and not on a Host that was asked: there was nothing to bring.
    pub(super) absent: usize,
    /// Deliberately removed on the source Host or on the fallback Host.
    pub(super) removed: usize,
    pub(super) removed_elsewhere: usize,
    /// Not read there, or not taken here.
    pub(super) failed: usize,
    /// Why the first of those was not.
    pub(super) why: String,
}

impl Followed {
    /// What the administrator is told of them: the words for the sentence that says what
    /// came, and the lines that say what did not.
    pub(super) fn told(&self, way: &Way<'_>) -> (String, String) {
        let (from, session) = (way.from, way.session);
        let mut came = match self.arrived {
            0 => "no files".to_string(),
            1 => "the one file it published or shows".to_string(),
            many => format!("the {many} files it published or shows"),
        };
        if let (Some((other, _)), true) = (way.files_from, self.elsewhere > 0) {
            let count = match (self.elsewhere, self.arrived) {
                (1, 1) => "from".to_string(),
                (1, _) => "one of them from".to_string(),
                (all, arrived) if all == arrived => "all from".to_string(),
                (some, _) => format!("{some} of them from"),
            };
            came.push_str(&format!(" ({count} the Host at {other})"));
        }
        let mut more = String::new();
        let again = format!("`clarp-host import --files --from {from} --session {session}");
        let (one, many) = (self.absent == 1, self.absent);
        match (self.absent, way.files_from) {
            (0, _) => {}
            (_, Some((other, _))) => more.push_str(&format!(
                "{} on neither Host ({from}, {other}): there was nothing to bring.\n",
                if one {
                    "One file that it names is".to_string()
                } else {
                    format!("{many} files that it names are")
                }
            )),
            // A conversation that came from another Host names files that stayed there.
            (_, None) => more.push_str(&format!(
                "{} not on the Host at {from} either: there was nothing to bring. If another \
                 Host has {}, {again} --files-from ADDR:PORT` can bring {} before the move finishes.\n",
                if one {
                    "One file that it names is".to_string()
                } else {
                    format!("{many} files that it names are")
                },
                if one { "it" } else { "them" },
                if one { "it" } else { "them" },
            )),
        }
        for (count, at) in [
            (self.removed, Some(from)),
            (
                self.removed_elsewhere,
                way.files_from.map(|(other, _)| other),
            ),
        ] {
            let Some(at) = at else { continue };
            match count {
                0 => {}
                1 => more.push_str(&format!("One file was removed on the Host at {at}.\n")),
                many => more.push_str(&format!("{many} files were removed on the Host at {at}.\n")),
            }
        }
        match self.failed {
            0 => {}
            1 => more.push_str(&format!(
                "One file did not arrive ({}): {again}` tries it again.\n",
                self.why
            )),
            many => more.push_str(&format!(
                "{many} files did not arrive (the first: {}): {again}` tries them again.\n",
                self.why
            )),
        }
        (came, more)
    }
}

/// Where a file a move wanted was found.
enum Brought {
    /// On the Host the agent is on.
    There,
    /// On the other Host that was asked.
    Elsewhere,
    Nowhere,
    Removed,
    RemovedElsewhere,
}

/// Reads one file from the Host the agent is on, or from the other Host that may be asked,
/// and gives it to this one under the id it has.
fn bring(way: &Way<'_>, want: &Wanted) -> Result<Brought, String> {
    enum FileReply {
        Available(String, Vec<u8>),
        Missing,
        Removed,
    }

    let path = format!("/media/{}", ids::in_a_link(&want.id));
    let asked = |address: &str, token: &str| -> Result<FileReply, String> {
        match exchange("GET", address, &path, token, &[], &[])? {
            (200, declared, bytes) => Ok(FileReply::Available(declared, bytes)),
            (404, _, _) => Ok(FileReply::Missing),
            (410, _, _) => Ok(FileReply::Removed),
            (other, _, _) => Err(format!("the Host at {address} answered {other} for it")),
        }
    };
    let (found, declared, bytes) = match asked(way.from, way.source_token)? {
        FileReply::Available(declared, bytes) => (Brought::There, declared, bytes),
        // A tombstone records a deliberate removal. Do not bring back another copy.
        FileReply::Removed => return Ok(Brought::Removed),
        FileReply::Missing => match way.files_from {
            None => return Ok(Brought::Nowhere),
            Some((other, token)) => match asked(other, token)? {
                FileReply::Available(declared, bytes) => (Brought::Elsewhere, declared, bytes),
                FileReply::Missing => return Ok(Brought::Nowhere),
                FileReply::Removed => return Ok(Brought::RemovedElsewhere),
            },
        },
    };
    // Who published it is said as it is, when it is a word a header can carry.
    let fits = |text: &str| {
        text.bytes()
            .all(|byte| byte == b' ' || byte.is_ascii_graphic())
    };
    let created_by = Some(want.created_by.as_str()).filter(|by| fits(by));
    let mut said = vec![
        ("X-Session", ids::in_a_link(way.session)),
        ("X-Asset-Id", want.id.clone()),
        ("X-File-Name", ids::in_a_link(&want.name)),
        ("X-Caption", ids::in_a_link(&want.caption)),
        ("X-Created-By", created_by.unwrap_or("").to_string()),
        (
            "Content-Type",
            match want.mime.as_str() {
                "" => declared,
                kind => kind.to_string(),
            },
        ),
    ];
    if let Some(at) = want.created_at {
        said.push(("X-Created-At", at.to_string()));
    }
    if want.named_only {
        said.push(("X-Named-Only", "1".to_string()));
    }
    match exchange("POST", way.host, "/media", way.token, &said, &bytes)? {
        (200, _, _) => Ok(found),
        (status, _, answer) => {
            let answer: Value = serde_json::from_slice(&answer).unwrap_or(Value::Null);
            let why = answer["error"].as_str().unwrap_or("no reason given");
            Err(format!("this Host answered {status}: {why}"))
        }
    }
}

/// The files of an agent come with it: each is read from the Host it is on, or from the
/// other Host that may be asked, and given to this one under the id it has, which is what
/// names it. One that does not arrive does not keep the others from arriving.
pub(super) fn files(way: &Way<'_>, wanted: &[Wanted]) -> Followed {
    let mut followed = Followed::default();
    for want in wanted {
        match bring(way, want) {
            Ok(Brought::There) => followed.arrived += 1,
            Ok(Brought::Elsewhere) => {
                followed.arrived += 1;
                followed.elsewhere += 1;
            }
            Ok(Brought::Nowhere) => followed.absent += 1,
            Ok(Brought::Removed) => followed.removed += 1,
            Ok(Brought::RemovedElsewhere) => followed.removed_elsewhere += 1,
            Err(why) => {
                followed.failed += 1;
                if followed.why.is_empty() {
                    followed.why = why;
                }
            }
        }
    }
    followed
}

/// `clarp-host import`: moves an agent from another Host to this one, with its conversation,
/// its plans and goals, its library and its files.
///
/// It reads what any app reads from the other Host, and all of it before it gives this Host
/// anything: the agent's row in the snapshot, the conversation page by page, its plans, its
/// library, its pictures.
/// How an agent is heard on the Host it comes from, when it is heard its own way there: the
/// language it is spoken to in and the engines that hear it, in the order they are tried.
/// That Host keeps both under the agent's name, its persona or its session.
fn heard_as(from: &str, source_token: &str, agent: &Value) -> (Option<String>, Option<String>) {
    let Ok(settings) = get(from, "/transcription-providers", source_token) else {
        return (None, None);
    };
    let own = |entries: &Value| -> Option<String> {
        ["name", "persona", "session"].iter().find_map(|key| {
            let named = agent[*key].as_str()?.trim().to_lowercase();
            let entry = entries[named.as_str()].as_str()?.trim();
            (!entry.is_empty()).then(|| entry.to_string())
        })
    };
    (
        own(&settings["agent_languages"]),
        own(&settings["agent_engines"]),
    )
}

/// Sets how the agent is heard on this Host as it was heard where it comes from, and says
/// so. What cannot be set here does not undo the move: it is said, with why.
fn bring_hearing(way: &Way<'_>, agent: &Value) -> String {
    let (language, engines) = heard_as(way.from, way.source_token, agent);
    if language.is_none() && engines.is_none() {
        return String::new();
    }
    // Here it is known by its session, which is its own.
    let its_own = |text: &str| -> Value {
        let mut entry = serde_json::Map::new();
        entry.insert(way.session.to_string(), Value::String(text.to_string()));
        Value::Object(entry)
    };
    let mut change = serde_json::Map::new();
    let mut said = Vec::new();
    if let Some(language) = &language {
        change.insert("agent_languages".to_string(), its_own(language));
        said.push(format!("in {language}"));
    }
    if let Some(engines) = &engines {
        change.insert("agent_engines".to_string(), its_own(engines));
        said.push(format!("by {}", engines.replace(',', ", then ")));
    }
    let said = said.join(", ");
    match post(
        way.host,
        "/transcription-providers",
        way.token,
        &Value::Object(change),
    ) {
        Ok((200, _)) => format!("It is heard here as it was there: {said}.\n"),
        Ok((status, answer)) => {
            let why = answer["error"].as_str().unwrap_or("no reason given");
            format!(
                "There it was heard {said}. That could not be set here ({status}): {why}. \
                 Until it is, it is heard like every agent of this Host.\n"
            )
        }
        Err(why) => format!(
            "There it was heard {said}. That could not be set here: {why}. Until it is, it is \
             heard like every agent of this Host.\n"
        ),
    }
}

/// The snapshot names Janitors explicitly. Older snapshots may omit the flag.
pub(crate) fn movable(agent: &Value) -> Result<(), &'static str> {
    if agent["is_janitor"] == true {
        return Err(
            "A Janitor cannot be moved. Use this Host's own built-in Janitors, or create a custom Janitor here from its definition.",
        );
    }
    Ok(())
}

/// The source's ordinary read is insufficient to recreate this kind. Keep that
/// decision here so a source with a migration export can supply it instead.
fn left_on_source(artifact: &Value) -> Option<String> {
    if artifact["type"] != "render_spec" {
        return None;
    }
    let id = artifact["artifact_id"].as_str().unwrap_or("");
    let title = artifact["title"].as_str().unwrap_or("");
    Some(format!("  {id:?} — {title:?}"))
}

fn skipped_report(left: &[String]) -> String {
    if left.is_empty() {
        return String::new();
    }
    let count = left.len();
    let kind = if count == 1 {
        "render spec"
    } else {
        "render specs"
    };
    format!(
        "Left on the source Host: {count} {kind}.\n{}\n",
        left.join("\n")
    )
}

fn snapshot_agent<'a>(snapshot: &'a Value, session: &str, host: &str) -> Result<&'a Value, String> {
    snapshot["agents"]
        .as_array()
        .and_then(|agents| agents.iter().find(|agent| agent["session"] == session))
        .ok_or_else(|| format!("the Host at {host} has no agent called {session}"))
}

fn has_move_mark(info: &Value) -> bool {
    info["capabilities"]["features"]
        .as_array()
        .is_some_and(|features| features.iter().any(|feature| feature == "agent_moved"))
}

fn move_target(way: &Way<'_>) -> Result<Value, String> {
    let identity = get(way.host, "/pairing/identity", "")?;
    let need = |key: &str| {
        identity[key]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| format!("this Host's pairing identity is missing {key}"))
    };
    Ok(json!({"host": need("name")?, "id": need("server_id")?}))
}

fn move_request(way: &Way<'_>, target: &Value) -> Result<Value, String> {
    let body = json!({"session": way.session, "moved_to": target});
    let (status, answer) = post(way.from, "/agent-moved", way.source_token, &body)?;
    if status != 200 || answer["ok"] != true {
        let error = answer["error"].as_str().unwrap_or("no error received");
        return Err(format!(
            "the source answered {status} to POST /agent-moved: {error}"
        ));
    }
    let confirmed = if target.is_null() {
        answer.get("moved") == Some(&Value::Null)
    } else {
        answer["moved"]["to"] == *target
    };
    if answer["session"] != way.session || !confirmed {
        return Err("the source answered 200 without confirming the requested move state".into());
    }
    Ok(answer)
}

fn manual_handoff(way: &Way<'_>) -> String {
    format!(
        "It is still on the Host at {} too. Archive it there, so that only one of the two takes its turns.\n\
         Here it is held until then: all messages and automatic work wait. Resume it here when it is archived there: the app's Resume, \
         or POST /turn-queue/resume.",
        way.from
    )
}

fn source_idle(way: &Way<'_>, agent_id: &Value, target: Option<&Value>) -> Result<(), String> {
    let snapshot = get(way.from, "/agents/snapshot", way.source_token)?;
    let agent = snapshot_agent(&snapshot, way.session, way.from)?;
    if !agent_id.is_string() || agent["agent_id"] != *agent_id {
        return Err("the source agent's identity changed during the move".into());
    }
    if target.is_some_and(|target| &agent["moved"]["to"] != target) {
        return Err("the source no longer confirms this move mark".into());
    }
    if agent["busy"] != false {
        return Err("the source has not confirmed the agent is idle".into());
    }
    Ok(())
}

const HOLD_UNCONFIRMED: &str =
    "The move is incomplete: this Host did not confirm the hold. The source was not marked moved.";

fn finish_handoff(way: &Way<'_>, agent_id: &Value, held: bool, files: &Followed) -> String {
    let unfinished = |why: &str| {
        format!(
            "The move is incomplete: {why}. The copy here stays held. It is on both Hosts until \
             marked moved or archived on the Host at {}.",
            way.from
        )
    };
    if !held {
        return HOLD_UNCONFIRMED.into();
    }
    if files.failed != 0 {
        return unfinished(&format!(
            "{} file(s) could not be transferred ({})",
            files.failed, files.why
        ));
    }
    let info = match get(way.from, "/server-info", way.source_token) {
        Ok(info) => info,
        Err(why) => return unfinished(&why),
    };
    if !has_move_mark(&info) {
        return manual_handoff(way);
    }
    let target = match move_target(way) {
        Ok(target) => target,
        Err(why) => return unfinished(&why),
    };
    if info["server_id"] == target["id"] {
        return unfinished("the source and destination are the same Host");
    }
    if let Err(why) = source_idle(way, agent_id, None) {
        return unfinished(&why);
    }
    if let Err(why) = move_request(way, &target) {
        return unfinished(&why);
    }

    let marked = format!(
        "It is marked moved on the Host at {}. Its turn-start doors there now refuse it.",
        way.from
    );
    // A turn may have started since the first snapshot. The source's mark lets it finish.
    if let Err(why) = source_idle(way, agent_id, Some(&target)) {
        return format!("The source accepted the move mark. The copy here stays held: {why}.");
    }
    let resumed = match post(
        way.host,
        "/turn-queue/resume",
        way.token,
        &json!({"session": way.session}),
    ) {
        Ok((200, answer)) if answer["session"] == way.session && answer["paused"] == false => {
            return format!("{marked} It is resumed here.");
        }
        Ok((status, answer)) => {
            let why = answer["error"]
                .as_str()
                .unwrap_or("no resumed queue was confirmed");
            format!("this Host answered {status} to POST /turn-queue/resume: {why}")
        }
        Err(why) => why,
    };
    // The resume might have landed before the connection was lost. Read back before saying
    // what the destination is doing. The source is already fenced by its mark.
    let path = format!("/turn-queue?session={}", ids::in_a_link(way.session));
    match get(way.host, &path, way.token) {
        Ok(state) if state["paused"] == false => {
            format!("{marked} It is resumed here. The resume receipt was unclear: {resumed}.")
        }
        Ok(state) if state["paused"] == true => {
            format!("{marked} The copy here stays held: {resumed}.")
        }
        _ => format!("{marked} The queue state here could not be confirmed: {resumed}."),
    }
}

/// An explanation when a files-only retry must leave the two Hosts alone. Otherwise
/// the destination has confirmed a held copy of the same agent.
fn files_handoff_status(way: &Way<'_>, there: &Value) -> Result<Option<String>, String> {
    let local = get(way.host, "/agents/snapshot", way.token)?;
    let here = snapshot_agent(&local, way.session, way.host)?;
    if !there["agent_id"].is_string() || here["agent_id"] != there["agent_id"] {
        return Err("this Host has a different agent under that session".into());
    }
    if !there["moved"].is_null() {
        let target = move_target(way)?;
        if there["moved"]["to"]["id"] != target["id"] {
            return Err("the source is marked moved to a different Host".into());
        }
        // A hold after the source was marked may be a later Stop. Leave it in place.
        let reported = match here["queue_paused"].as_bool() {
            Some(false) => "The move is already finished.",
            Some(true) => {
                "The source is already marked moved to this Host. The copy here stays held."
            }
            None => {
                "The source is already marked moved to this Host. The queue state here could not be confirmed."
            }
        };
        return Ok(Some(reported.into()));
    }
    if here["queue_paused"] != true || !here["moved"].is_null() {
        return Ok(Some(HOLD_UNCONFIRMED.into()));
    }
    Ok(None)
}

fn take_move_back(way: &Way<'_>) -> Result<String, String> {
    let source = get(way.from, "/agents/snapshot", way.source_token)?;
    let there = snapshot_agent(&source, way.session, way.from)?;
    if !has_move_mark(&get(way.from, "/server-info", way.source_token)?) {
        return Err("the source Host does not advertise agent_moved".into());
    }
    let target = move_target(way)?;
    if there["moved"]["to"]["id"] != target["id"] {
        return Err("the source has no move mark for this Host".into());
    }
    let local = get(way.host, "/agents/snapshot", way.token)?;
    let here = snapshot_agent(&local, way.session, way.host)?;
    if !there["agent_id"].is_string() || here["agent_id"] != there["agent_id"] {
        return Err("this Host has a different agent under that session".into());
    }
    if here["busy"] != false {
        return Err(
            "this Host has not confirmed the imported agent is idle; the source stays marked moved"
                .into(),
        );
    }
    let hold = json!({"session": way.session, "reason": "taking the move back"});
    let (status, stopped) = post(way.host, "/stop", way.token, &hold).map_err(|why| {
        format!("could not hold this Host's copy: {why}; the source stays marked moved")
    })?;
    if status != 200 || stopped["ok"] != true || stopped["queue_paused"] != true {
        let why = stopped["error"]
            .as_str()
            .unwrap_or("no mailbox hold was confirmed");
        return Err(format!(
            "this Host answered {status} to POST /stop: {why}; the source stays marked moved"
        ));
    }
    let local = get(way.host, "/agents/snapshot", way.token)?;
    let here = snapshot_agent(&local, way.session, way.host)?;
    if here["agent_id"] != there["agent_id"]
        || here["busy"] != false
        || here["queue_paused"] != true
    {
        return Err("this Host no longer confirms an idle, held copy of the agent; the source stays marked moved".into());
    }
    move_request(way, &Value::Null).map_err(|why| {
        format!("this Host's copy stays held; the return could not be confirmed: {why}")
    })?;
    Ok(format!(
        "{} is held here. What it did here since the move stays here. The source Host at {} goes on from where it was.",
        way.session, way.from
    ))
}

pub fn import(
    args: impl Iterator<Item = String>,
    source_token: &str,
    token: &str,
    files_token: &str,
) -> Result<String, String> {
    let mut args = args.peekable();
    match args.peek().map(String::as_str) {
        Some("--devices") => {
            args.next();
            return import_devices::run(args);
        }
        Some("--settings") => {
            args.next();
            return import_settings::run(args);
        }
        Some("--jobs") => {
            args.next();
            return import_jobs::run(args);
        }
        _ => {}
    }
    let (mut from, mut session, mut only_files, mut back) = (None, None, false, false);
    let mut files_from: Option<String> = None;
    let mut host = "127.0.0.1:7690".to_string();
    while let Some(arg) = args.next() {
        let mut value = |what: &str| args.next().ok_or(format!("{arg} needs {what}"));
        match arg.as_str() {
            "--from" => from = Some(value("an address")?),
            "--session" => session = Some(value("a session name")?),
            "--host" => host = value("an address")?,
            "--files" => only_files = true,
            "--back" => back = true,
            "--files-from" => files_from = Some(value("an address")?),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let from = from.ok_or("the move needs --from: the address of the Host the agent is on")?;
    let session = session.ok_or("the move needs --session: the agent's session name")?;

    let way = Way {
        from: &from,
        source_token,
        files_from: files_from.as_deref().map(|other| (other, files_token)),
        host: &host,
        token,
        session: &session,
    };
    if back {
        if only_files || files_from.is_some() {
            return Err("--back cannot be combined with file transfer options".into());
        }
        return take_move_back(&way);
    }
    let snapshot = get(&from, "/agents/snapshot", source_token)?;
    let agent = snapshot_agent(&snapshot, &session, &from)?.clone();
    movable(&agent)?;
    if only_files && let Some(status) = files_handoff_status(&way, &agent)? {
        return Ok(status);
    }
    if agent["busy"] == true && !only_files {
        return Err(format!(
            "{session} is in the middle of a turn on the Host at {from}: let it end first"
        ));
    }
    // The conversation: the newest page, then further back until nothing is older.
    let mut turns: Vec<Value> = Vec::new();
    let mut path = format!("/log?session={}&limit={PAGE}", ids::in_a_link(&session));
    loop {
        let page = get(&from, &path, source_token)?;
        let rows = page["turns"].as_array().cloned().unwrap_or_default();
        let Some(oldest) = rows.first().and_then(|row| row["id"].as_str()) else {
            break;
        };
        path = format!(
            "/log?session={}&limit={PAGE}&before={}",
            ids::in_a_link(&session),
            ids::in_a_link(oldest)
        );
        turns.splice(0..0, rows);
        if page["has_more"] != true {
            break;
        }
    }
    let count = turns.len();
    // What it is committed to: its plans as the other Host shows them, each goal with the
    // newest of its documents.
    let listed = get(
        &from,
        &format!("/task-plans?session={}", ids::in_a_link(&session)),
        source_token,
    )?;
    let mut plans: Vec<Value> = Vec::new();
    for plan in listed["plans"].as_array().cloned().unwrap_or_default() {
        let plan_id = plan["plan_id"].as_str().unwrap_or("");
        let named = plan["goal"]["documents"].as_array().cloned();
        let mut documents: Vec<Value> = Vec::new();
        for name in named
            .iter()
            .flatten()
            .filter_map(|row| row["name"].as_str())
        {
            let path = format!(
                "/task-plan/document?plan_id={}&name={}",
                ids::in_a_link(plan_id),
                ids::in_a_link(name)
            );
            documents.push(get(&from, &path, source_token)?["document"].clone());
        }
        let mut moved = json!({"plan":plan,"documents":documents});
        if plan["goal"].is_object() {
            let mut after = 0;
            let mut events = Vec::new();
            loop {
                let path = format!(
                    "/goal-ledger?plan_id={}&after={after}&limit=500",
                    ids::in_a_link(plan_id)
                );
                let page = get(&from, &path, source_token)?;
                let rows = page["events"]
                    .as_array()
                    .ok_or("invalid goal ledger page")?;
                events.extend(rows.iter().cloned());
                if page["has_more"] != true {
                    break;
                }
                let next = page["next_after"]
                    .as_i64()
                    .filter(|n| *n > after)
                    .ok_or("goal ledger cursor did not advance")?;
                after = next;
            }
            if !events.is_empty() || plan["ledger"]["event_count"] == 0 {
                moved["events"] = Value::Array(events);
            }
        }
        plans.push(moved);
    }
    // What it made and asked: its library, a page of it at a time, and for a report what
    // it was, version by version.
    let mut library: Vec<Value> = Vec::new();
    let mut left = Vec::new();
    let mut offset = 0;
    loop {
        let path = format!(
            "/artifacts?session={}&order=created&limit=500&offset={offset}",
            ids::in_a_link(&session)
        );
        let page = get(&from, &path, source_token)?;
        let rows = page["artifacts"].as_array().cloned().unwrap_or_default();
        let count = rows.len();
        offset += count;
        for artifact in rows {
            if let Some(line) = left_on_source(&artifact) {
                left.push(line);
                continue;
            }
            let mut revisions: Vec<Value> = Vec::new();
            if artifact["type"] == "html_form" && artifact["read_only"] == true {
                let id = ids::in_a_link(artifact["artifact_id"].as_str().unwrap_or(""));
                let was = get(
                    &from,
                    &format!("/artifacts/{id}/revisions?limit=100"),
                    source_token,
                )?;
                let versions = was["revisions"].as_array().cloned().unwrap_or_default();
                for version in versions
                    .iter()
                    .filter_map(|entry| entry["version"].as_str())
                {
                    let path = format!(
                        "/artifacts/{id}/revisions?version={}",
                        ids::in_a_link(version)
                    );
                    revisions.push(get(&from, &path, source_token)?["revision"].clone());
                }
            }
            library.push(json!({ "artifact": artifact, "revisions": revisions }));
        }
        if count < 500 {
            break;
        }
    }
    // The files: its pictures as the other Host lists them, and what its library, its plans
    // and its conversation name.
    let gallery = get(
        &from,
        &format!("/media?session={}&limit=500", ids::in_a_link(&session)),
        source_token,
    )?;
    let gallery = gallery["assets"].as_array().cloned().unwrap_or_default();
    let skipped = skipped_report(&left);
    let wants = wanted(&gallery, &library, &plans, &turns);
    if only_files {
        let followed = files(&way, &wants);
        let (came, more) = followed.told(&way);
        let handoff = if followed.failed == 0 {
            let source = get(&from, "/agents/snapshot", source_token)?;
            let there = snapshot_agent(&source, &session, &from)?;
            if there["agent_id"] != agent["agent_id"] {
                return Err("the source agent's identity changed during the move".into());
            }
            match files_handoff_status(&way, there)? {
                Some(status) => status,
                None => finish_handoff(&way, &agent["agent_id"], true, &followed),
            }
        } else {
            finish_handoff(&way, &agent["agent_id"], true, &followed)
        };
        return Ok(format!(
            "{session} has {came} here.\n{skipped}{more}{handoff}"
        ));
    }
    let made = match library.len() {
        0 => String::new(),
        1 => ", the one thing in its library".to_string(),
        many => format!(", the {many} things in its library"),
    };
    let committed = match plans.len() {
        0 => made,
        1 => format!("{made}, its plan"),
        many => format!("{made}, its {many} plans"),
    };
    // Who it is there comes with it. How it speaks: as the persona of its name speaks there
    // (an agent's row does not say). And the picture it has of its own.
    let mut agent = agent;
    let called = agent["persona"].as_str().unwrap_or("").to_string();
    let personas = snapshot["personas"].as_array().into_iter().flatten();
    let way_of_speaking = personas
        .filter(|persona| {
            let name = persona["name"].as_str();
            name.is_some_and(|name| name.eq_ignore_ascii_case(&called))
        })
        .find_map(|persona| persona["personality"].as_str())
        .unwrap_or("");
    if !way_of_speaking.is_empty() {
        agent["personality"] = json!(way_of_speaking);
    }
    let own_face = agent["avatar_url"].as_str().unwrap_or("");
    let mut avatar_not_carried = None;
    let picture = if own_face.starts_with("/avatars/") {
        match exchange("GET", &from, own_face, source_token, &[], &[]) {
            Ok((200, _, bytes)) if bytes.len() <= clarp_kernel::personas::AVATAR_MOST => {
                Some(clarp_kernel::python::b64encode(&bytes))
            }
            Ok((200, _, _)) => {
                avatar_not_carried = Some("too large".to_owned());
                None
            }
            Ok((status, _, _)) => {
                avatar_not_carried = Some(format!("source returned HTTP {status}"));
                None
            }
            Err(_) => {
                avatar_not_carried = Some("source unavailable".to_owned());
                None
            }
        }
    } else {
        None
    };
    // The portraits it keeps, each with its picture: the one it wears among them, so that
    // it is the same portrait here, chosen from the same file of its gallery.
    let kept = get(
        &from,
        &format!("/agent-portraits?session={}", ids::in_a_link(&session)),
        source_token,
    )?;
    let mut portraits: Vec<Value> = Vec::new();
    for portrait in kept["portraits"].as_array().into_iter().flatten() {
        let address = portrait["url"].as_str().unwrap_or("");
        if address.is_empty() {
            continue;
        }
        match exchange("GET", &from, address, source_token, &[], &[])? {
            (200, _, bytes) if bytes.len() <= clarp_kernel::personas::AVATAR_MOST => portraits.push(json!({
                "portrait_id": portrait["portrait_id"], "media_asset_id": portrait["media_asset_id"],
                "created_by": portrait["created_by"], "created_at": portrait["created_at"],
                "picture": clarp_kernel::python::b64encode(&bytes),
            })),
            (200, _, _) => {}
            (status, _, _) => {
                return Err(format!(
                    "the Host at {from} answered {status} for a portrait {session} keeps"
                ));
            }
        }
    }
    let asked = json!({
        "agent": agent, "from": format!("http://{from}"), "turns": turns, "plans": plans,
        "library": library, "picture": picture, "portraits": portraits,
    });
    let (status, answer) = post(&host, "/agents/import", token, &asked)?;
    if status != 200 {
        let why = answer["error"].as_str().unwrap_or("no reason given");
        return Err(format!("this Host refused ({status}): {why}"));
    }
    let avatar_not_carried = answer["avatar_not_carried"]
        .as_str()
        .or(avatar_not_carried.as_deref())
        .map_or_else(String::new, |why| format!("avatar not carried: {why}\n"));
    let cwd_created = answer["cwd_created"]
        .as_str()
        .map_or_else(String::new, |cwd| {
            format!("created working directory: {cwd}\n")
        });
    // The agent is here. Its files follow: one that does not arrive does not undo the move.
    let followed = files(&way, &wants);
    let (came, more) = followed.told(&way);
    // And how it is heard, when it is heard its own way.
    let heard = bring_hearing(&way, &agent);
    let handoff = finish_handoff(&way, &agent["agent_id"], answer["held"] == true, &followed);
    Ok(format!(
        "{session} is on this Host now, with the {count} rows of its conversation{committed} and {came}.\n\
         {avatar_not_carried}{cwd_created}{skipped}{more}{heard}{handoff}"
    ))
}
