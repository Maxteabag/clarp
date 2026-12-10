//! The spool: the hand-over between the shim and the server.
//!
//! A shim owns one tool process and appends everything that process says to one file, a record
//! per line. The server reads that file from a byte offset it keeps in its own log. Nothing else
//! connects the two for output: if the server restarts, the shim keeps appending and the new
//! server continues from its offset. A reader only ever takes whole lines, so a record that was
//! half written when the reader looked, or when the machine died, is simply not there yet.
//!
//! A record is one line of JSON: `{"t": <ms since the epoch>, "s": "<source>", "d": <data>}`.
//!
//! | source | data |
//! |---|---|
//! | `out`, `err` | one line the tool printed, as a string |
//! | `hook` | `{"name": ..., "data": ...}`: what a hook of the tool reported |
//! | `shim` | a [`ShimEvent`]: the process was spawned, is being stopped, is gone |

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What the shim itself has to say about the process it owns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum ShimEvent {
    /// The conversation assigned to the child, synced before the child can read the prompt.
    Session {
        id: String,
    },
    Spawned {
        pid: u32,
    },
    /// The launch opted into streaming input until this record type.
    InputOpen {
        shim_pid: u32,
        shim_start: String,
        tool_pid: u32,
        tool_start: String,
        group: u32,
        projects: PathBuf,
    },
    SpawnFailed {
        error: String,
    },
    /// A signal the Host did not send reached the shim (the Host stops a turn through the
    /// shim's socket, never by a signal): something outside the Host ended the turn. The shim
    /// ends its tool for it, as for a stop. Written once, before the stop's own records.
    Signalled {
        signal: String,
    },
    /// Someone asked for the process to end; this is the signal it was sent.
    Stopping {
        signal: String,
    },
    /// The shim committed a hold's consumption before sending SIGKILL.
    Takeover {
        fence: u64,
        replaced_by: u64,
    },
    /// The shim committed a Transit checkpoint. The attempt is gone only after Exited.
    TransitCheckpoint {
        fence: u64,
    },
    /// The process is gone. A process that was killed has a signal and no code.
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "s", content = "d", rename_all = "kebab-case")]
pub enum Entry {
    Out(String),
    Err(String),
    Hook { name: String, data: Value },
    Shim(ShimEvent),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    /// Milliseconds since the epoch, on the shim's clock.
    pub t: i64,
    pub entry: Entry,
}

impl Serialize for Record {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("Record", 3)?;
        state.serialize_field("t", &self.t)?;
        match &self.entry {
            Entry::Out(text) => {
                state.serialize_field("s", "out")?;
                state.serialize_field("d", text)?;
            }
            Entry::Err(text) => {
                state.serialize_field("s", "err")?;
                state.serialize_field("d", text)?;
            }
            Entry::Hook { name, data } => {
                #[derive(Serialize)]
                struct HookRef<'a> {
                    name: &'a str,
                    data: &'a Value,
                }
                state.serialize_field("s", "hook")?;
                state.serialize_field("d", &HookRef { name, data })?;
            }
            Entry::Shim(event) => {
                state.serialize_field("s", "shim")?;
                state.serialize_field("d", event)?;
            }
        }
        state.end()
    }
}

impl<'de> Deserialize<'de> for Record {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{self, MapAccess, Visitor};
        use std::fmt;

        #[derive(Clone, Copy)]
        enum Source {
            Out,
            Err,
            Hook,
            Shim,
        }

        impl<'de> Deserialize<'de> for Source {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct SourceVisitor;
                impl Visitor<'_> for SourceVisitor {
                    type Value = Source;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("`out`, `err`, `hook`, or `shim`")
                    }
                    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                        match v {
                            "out" => Ok(Source::Out),
                            "err" => Ok(Source::Err),
                            "hook" => Ok(Source::Hook),
                            "shim" => Ok(Source::Shim),
                            other => Err(de::Error::unknown_variant(
                                other,
                                &["out", "err", "hook", "shim"],
                            )),
                        }
                    }
                }
                d.deserialize_str(SourceVisitor)
            }
        }

        #[derive(Deserialize)]
        struct HookData {
            name: String,
            data: Value,
        }

        enum Field {
            T,
            S,
            D,
            Ignore,
        }

        impl<'de> Deserialize<'de> for Field {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct FieldVisitor;
                impl Visitor<'_> for FieldVisitor {
                    type Value = Field;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("`t`, `s`, or `d`")
                    }
                    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                        match v {
                            "t" => Ok(Field::T),
                            "s" => Ok(Field::S),
                            "d" => Ok(Field::D),
                            _ => Ok(Field::Ignore),
                        }
                    }
                }
                d.deserialize_identifier(FieldVisitor)
            }
        }

        struct RecordVisitor;

        impl<'de> Visitor<'de> for RecordVisitor {
            type Value = Record;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a spool record object with `t`, `s`, and `d`")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut t: Option<i64> = None;
                let mut source: Option<Source> = None;
                let mut entry: Option<Entry> = None;
                let mut deferred_d: Option<Value> = None;

                while let Some(field) = map.next_key::<Field>()? {
                    match field {
                        Field::T => {
                            if t.is_some() {
                                return Err(de::Error::duplicate_field("t"));
                            }
                            t = Some(map.next_value()?);
                        }
                        Field::S => {
                            if source.is_some() {
                                return Err(de::Error::duplicate_field("s"));
                            }
                            source = Some(map.next_value()?);
                        }
                        Field::D => {
                            if entry.is_some() || deferred_d.is_some() {
                                return Err(de::Error::duplicate_field("d"));
                            }
                            // Fast path: `"s"` came before `"d"` (100% of SpoolWriter output),
                            // so deserialize directly into the typed Entry without buffering.
                            match source {
                                Some(Source::Out) => entry = Some(Entry::Out(map.next_value()?)),
                                Some(Source::Err) => entry = Some(Entry::Err(map.next_value()?)),
                                Some(Source::Hook) => {
                                    let h: HookData = map.next_value()?;
                                    entry = Some(Entry::Hook {
                                        name: h.name,
                                        data: h.data,
                                    });
                                }
                                Some(Source::Shim) => {
                                    entry = Some(Entry::Shim(map.next_value()?));
                                }
                                None => {
                                    deferred_d = Some(map.next_value()?);
                                }
                            }
                        }
                        Field::Ignore => {
                            let _: de::IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let t = t.ok_or_else(|| de::Error::missing_field("t"))?;
                let entry = match (entry, source, deferred_d) {
                    (Some(entry), _, _) => entry,
                    (None, Some(src), Some(val)) => match src {
                        Source::Out => {
                            Entry::Out(serde_json::from_value(val).map_err(de::Error::custom)?)
                        }
                        Source::Err => {
                            Entry::Err(serde_json::from_value(val).map_err(de::Error::custom)?)
                        }
                        Source::Hook => {
                            let h: HookData =
                                serde_json::from_value(val).map_err(de::Error::custom)?;
                            Entry::Hook {
                                name: h.name,
                                data: h.data,
                            }
                        }
                        Source::Shim => {
                            Entry::Shim(serde_json::from_value(val).map_err(de::Error::custom)?)
                        }
                    },
                    (None, None, _) => return Err(de::Error::missing_field("s")),
                    (None, Some(_), None) => return Err(de::Error::missing_field("d")),
                };
                Ok(Record { t, entry })
            }
        }

        deserializer.deserialize_struct("Record", &["t", "s", "d"], RecordVisitor)
    }
}

impl Record {
    /// Whether this record says the process is over, one way or the other.
    pub fn is_final(&self) -> bool {
        matches!(
            self.entry,
            Entry::Shim(ShimEvent::Exited { .. } | ShimEvent::SpawnFailed { .. })
        )
    }
}

/// The writing end. One process holds it: the shim.
pub struct SpoolWriter {
    file: File,
    buf: Vec<u8>,
}

impl SpoolWriter {
    /// Creates the spool of a new turn, with its directory. Fails with `AlreadyExists` when the
    /// spool is there: a turn has one shim, and the shim that made the file is the one.
    pub fn create(path: &Path) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(path)?;
        Ok(Self {
            file,
            buf: Vec::with_capacity(512),
        })
    }

    /// Opens the spool for appending, creating it and its directory when they are not there.
    pub fn open(path: &Path) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            file,
            buf: Vec::with_capacity(512),
        })
    }

    /// Appends one record as one line, in one write.
    pub fn append(&mut self, record: &Record) -> io::Result<()> {
        self.buf.clear();
        serde_json::to_writer(&mut self.buf, record).map_err(io::Error::other)?;
        self.buf.push(b'\n');
        let result = self.file.write_all(&self.buf);
        if self.buf.capacity() > 64 * 1024 {
            self.buf = Vec::with_capacity(512);
        }
        result
    }

    /// Commit a marker only if no byte has arrived after a fence. The single spool writer
    /// owns this check and append together. A failed write is rolled back to the fence.
    pub fn append_at_and_sync(&mut self, fence: u64, record: &Record) -> io::Result<bool> {
        if self.file.metadata()?.len() != fence {
            return Ok(false);
        }
        if let Err(error) = self.append(record).and_then(|()| self.sync()) {
            self.file.set_len(fence)?;
            self.sync()?;
            return Err(error);
        }
        Ok(true)
    }

    /// Makes what was appended survive a power loss. The shim does this for its own events.
    pub fn sync(&mut self) -> io::Result<()> {
        self.file.sync_data()
    }

    /// How far the spool goes, in bytes: the offset after the last record appended.
    pub fn end(&self) -> io::Result<u64> {
        self.file.metadata().map(|meta| meta.len())
    }
}

/// A line of the spool that is not a record. It is kept, not dropped: the reader moves past it and
/// the server can say where the spool was damaged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Damaged {
    pub offset: u64,
    pub why: String,
}

/// What a read found: the records, the damaged lines, and where the next read starts.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Read1 {
    pub records: Vec<Record>,
    /// The offset after each record's line, in the order of the records: where a reader that
    /// takes the records up to one of them goes on.
    pub ends: Vec<u64>,
    pub damaged: Vec<Damaged>,
    /// The offset after the last whole line. The server stores this with what it took.
    pub next_offset: u64,
}

/// The reading end. Any number of processes may read; none of them changes the file.
pub struct SpoolReader {
    path: PathBuf,
}

impl SpoolReader {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the spool is there at all: whether a shim ever took this turn.
    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// Reads the whole lines from `offset` on. A spool that does not exist yet is an empty one.
    pub fn read_from(&self, offset: u64) -> io::Result<Read1> {
        self.read_window(offset, u64::MAX, usize::MAX)
    }

    /// Reads whole lines that start at or after `from` and before `until`, at most `max_lines`
    /// of them. A long spool is read in windows, so that no read holds more than a window of it.
    pub fn read_window(&self, from: u64, until: u64, max_lines: usize) -> io::Result<Read1> {
        let mut found = Read1 {
            next_offset: from,
            ..Read1::default()
        };
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(found),
            Err(error) => return Err(error),
        };
        let len = file.metadata()?.len();
        if len <= from {
            return Ok(found);
        }
        let buf_cap = usize::try_from(len.saturating_sub(from))
            .unwrap_or(64 * 1024)
            .clamp(256, 64 * 1024);
        let mut reader = BufReader::with_capacity(buf_cap, file);
        reader.seek(SeekFrom::Start(from))?;
        let mut line = Vec::with_capacity(1024);
        let mut lines = 0usize;
        while found.next_offset < until && lines < max_lines {
            line.clear();
            let read = reader
                .by_ref()
                .take(MAX_LINE)
                .read_until(b'\n', &mut line)?;
            if read == 0 || line.last() != Some(&b'\n') {
                // The end, or a line still being written (or torn by a crash): not ours yet.
                // A line longer than MAX_LINE without an end is treated the same way.
                break;
            }
            match serde_json::from_slice::<Record>(&line[..line.len() - 1]) {
                Ok(record) => {
                    found.records.push(record);
                    found.ends.push(found.next_offset + read as u64);
                }
                Err(error) => found.damaged.push(Damaged {
                    offset: found.next_offset,
                    why: error.to_string(),
                }),
            }
            found.next_offset += read as u64;
            lines += 1;
            if line.capacity() > 64 * 1024 {
                line = Vec::with_capacity(1024);
            }
        }
        Ok(found)
    }
}

/// No record is longer than this. A tool that prints a longer line has it split by the shim.
pub const MAX_LINE: u64 = 16 * 1024 * 1024;

/// The longest piece of tool output the shim puts in one record.
pub const MAX_OUTPUT_CHUNK: usize = 4 * 1024 * 1024;

/// What the words of a launch begin with whose tool was to run in a folder that is gone: the
/// Host's own words, before it starts anything, and the shim's in a `spawn-failed` record when
/// the folder went after the Host looked. Whoever reads them (`clarp_kernel::failures`) reads
/// them by this mark, so it is written in this one place.
pub const FOLDER_MISSING_MARK: &str = "folder_missing:";

/// What comes after the mark where the path is there and is no folder.
pub const NOT_A_FOLDER: &str = "not a folder:";

/// The words of a launch in this folder, which is gone, or which is no folder.
pub fn folder_missing(dir: &str, not_a_folder: bool) -> String {
    if not_a_folder {
        format!("{FOLDER_MISSING_MARK} {NOT_A_FOLDER} {dir}")
    } else {
        format!("{FOLDER_MISSING_MARK} {dir}")
    }
}

/// The words a launch in this folder fails with when nothing can be started in it: it is not
/// there, a part of its path is no folder, or it is no folder itself. `None` while it is a
/// folder, and also where looking at it failed otherwise (a mount that is away for a moment, a
/// parent that may not be searched): that may pass, and the launch is tried as before.
pub fn folder_gone(dir: &Path) -> Option<String> {
    match std::fs::metadata(dir) {
        Ok(found) if found.is_dir() => None,
        Ok(_) => Some(folder_missing(&dir.display().to_string(), true)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Some(folder_missing(&dir.display().to_string(), false))
        }
        Err(_) => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
