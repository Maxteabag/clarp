use serde_json::Value;

use crate::ids;

use super::super::{exchange, get, post};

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
pub(in crate::admin) struct Wanted {
    pub(in crate::admin) id: String,
    pub(in crate::admin) name: String,
    pub(in crate::admin) caption: String,
    pub(in crate::admin) created_by: String,
    /// Its kind where that is known. Where it is not, the Host it is read from says it.
    pub(in crate::admin) mime: String,
    pub(in crate::admin) created_at: Option<i64>,
    /// Named, and not known to be the agent's own.
    pub(in crate::admin) named_only: bool,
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
pub(in crate::admin) fn wanted(gallery: &[Value], library: &[Value], plans: &[Value], rows: &[Value]) -> Vec<Wanted> {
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
pub(in crate::admin) struct Way<'a> {
    pub(in crate::admin) from: &'a str,
    pub(in crate::admin) source_token: &'a str,
    /// Another Host that is asked for a file the first does not have, and its token.
    pub(in crate::admin) files_from: Option<(&'a str, &'a str)>,
    pub(in crate::admin) host: &'a str,
    pub(in crate::admin) token: &'a str,
    pub(in crate::admin) session: &'a str,
}

/// How the files of a move fared.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::admin) struct Followed {
    pub(in crate::admin) arrived: usize,
    /// Of those that arrived, how many the other Host had and the first did not.
    pub(in crate::admin) elsewhere: usize,
    /// Named, and not on a Host that was asked: there was nothing to bring.
    pub(in crate::admin) absent: usize,
    /// Deliberately removed on the source Host or on the fallback Host.
    pub(in crate::admin) removed: usize,
    pub(in crate::admin) removed_elsewhere: usize,
    /// Not read there, or not taken here.
    pub(in crate::admin) failed: usize,
    /// Why the first of those was not.
    pub(in crate::admin) why: String,
}

impl Followed {
    /// What the administrator is told of them: the words for the sentence that says what
    /// came, and the lines that say what did not.
    pub(in crate::admin) fn told(&self, way: &Way<'_>) -> (String, String) {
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
pub(in crate::admin) fn files(way: &Way<'_>, wanted: &[Wanted]) -> Followed {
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
pub(super) fn bring_hearing(way: &Way<'_>, agent: &Value) -> String {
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

