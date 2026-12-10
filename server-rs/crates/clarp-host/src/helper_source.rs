//! Filesystem evidence for Claude helper cells. One blocking-pool reader owns
//! the cache for a bound session. Live tool state always comes from its stream.
use crate::files::{beneath, open, open_beneath};
use clarp_kernel::helper_cells::{self, Children};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const META_BYTES: u64 = 64 * 1024;

#[derive(PartialEq, Eq, Clone, Copy)]
struct Stamp {
    device: u64,
    inode: u64,
    bytes: u64,
    seconds: i64,
    nanos: i64,
}
impl From<&Metadata> for Stamp {
    fn from(m: &Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
            bytes: m.len(),
            seconds: m.ctime(),
            nanos: m.ctime_nsec(),
        }
    }
}
#[derive(Default)]
struct Parent {
    stamp: Option<Stamp>,
    offset: u64,
    lines: crate::native_lines::Lines,
    cells: BTreeMap<String, Value>,
    meta_ids: BTreeSet<String>,
    changed: bool,
}
impl Parent {
    fn record(&mut self, line: &[u8]) {
        let Ok(r) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        let kind = r["type"].as_str().unwrap_or("");
        if kind == "queue-operation" {
            if let Some(text) = r["content"].as_str() {
                self.notify(text);
            }
            return;
        }
        if !matches!(kind, "assistant" | "user") {
            return;
        }
        if r["isMeta"] == true {
            if let Some(id) = r["uuid"].as_str() {
                self.meta_ids.insert(id.to_owned());
            }
            return;
        }
        if kind == "assistant"
            && (clarp_backend::history::made_up(&r)
                || r["parentUuid"]
                    .as_str()
                    .is_some_and(|id| self.meta_ids.contains(id)))
        {
            return;
        }
        let content = &r["message"]["content"];
        let mut texts = Vec::new();
        for b in content.as_array().into_iter().flatten() {
            match b["type"].as_str() {
                Some("tool_use")
                    if b["name"].as_str().is_some_and(helper_cells::is_helper)
                        && clarp_kernel::python::truthy(&b["id"]) =>
                {
                    let id = b["id"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| clarp_kernel::python::repr(&b["id"]));
                    self.changed = true;
                    self.cells
                        .insert(id.clone(), helper_cells::started(&id, &b["input"]));
                }
                Some("tool_result") => {
                    if let Some(c) = b["tool_use_id"]
                        .as_str()
                        .and_then(|id| self.cells.get_mut(id))
                    {
                        self.changed = true;
                        helper_cells::returned(c, b, &r["toolUseResult"]);
                    }
                }
                Some("text") if kind == "user" => texts.extend(b["text"].as_str()),
                _ => {}
            }
        }
        if kind == "user" {
            if let Some(text) = content.as_str() {
                self.notify(text)
            } else if !texts.is_empty() {
                self.notify(&texts.join("\n"));
            }
        }
    }
    fn notify(&mut self, text: &str) {
        helper_cells::notifications(text, |id, status, agent, result| {
            if let Some(cell) = self.cells.get_mut(id) {
                self.changed = true;
                helper_cells::notified(cell, status, agent, result);
            }
        });
    }
    fn consume(&mut self, bytes: &[u8]) -> usize {
        let mut lines = std::mem::take(&mut self.lines);
        let used = lines.feed(bytes, self.offset, usize::MAX, |record, _| {
            self.record(record);
            true
        });
        self.offset += used as u64;
        self.lines = lines;
        used
    }
}
#[derive(Default)]
pub struct HelperSource {
    metas: BTreeMap<String, (Stamp, Option<String>)>,
    pub(crate) children: Children,
    parent: Parent,
    provider: ProviderReader,
    parent_path: Option<(Stamp, PathBuf, PathBuf)>,
    available: bool,
    pub(crate) recovered_through: Option<u64>,
    #[cfg(test)]
    counts: [usize; 3],
    #[cfg(test)]
    io_counts: [usize; 2],
}
impl HelperSource {
    pub(crate) fn seed(&mut self, file: &File, text: &str) -> io::Result<()> {
        let stamp = Stamp::from(&file.metadata()?);
        self.parent.consume(text.as_bytes());
        self.parent.stamp = Some(stamp);
        self.available = true;
        Ok(())
    }
    fn directory(&mut self, root: &Path, parent: &Path) -> Children {
        let mut found = Children::new();
        let Some(dir) = parent
            .parent()
            .zip(parent.file_stem())
            .map(|(p, s)| p.join(s).join("subagents"))
        else {
            return found;
        };
        let Some(relative) = dir.strip_prefix(root).ok().and_then(|p| p.to_str()) else {
            return found;
        };
        let Ok((_, handle)) = open_beneath(root, relative, true) else {
            self.metas.clear();
            return found;
        };
        let Ok(entries) = std::fs::read_dir(crate::files::fd_path(&handle)) else {
            return found;
        };
        #[cfg(test)]
        {
            self.counts[0] += 1;
        }
        let mut metas = Vec::new();
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Some(suffix) = name.strip_prefix("agent-") else {
                continue;
            };
            if let Some(id) = suffix.strip_suffix(".jsonl")
                && clarp_kernel::native_session_name(id)
            {
                found.insert(id.into(), dir.join(name).display().to_string());
            } else if let Some(id) = suffix.strip_suffix(".meta.json")
                && clarp_kernel::native_session_name(id)
                && let Ok(m) = entry.metadata()
            {
                metas.push((id.to_owned(), name, Stamp::from(&m)));
            }
        }
        let mut old = std::mem::take(&mut self.metas);
        for (id, name, stamp) in metas {
            let Some(path) = found.get(&id).cloned() else {
                continue;
            };
            let call = if let Some((_, call)) = old.remove(&name).filter(|(was, _)| *was == stamp) {
                call
            } else if stamp.bytes > META_BYTES {
                None
            } else {
                open(&beneath(&handle, &name), false).ok().and_then(|file| {
                    let m = file.metadata().ok()?;
                    if !m.is_file() || Stamp::from(&m) != stamp {
                        return None;
                    }
                    #[cfg(test)]
                    {
                        self.counts[1] += 1;
                    }
                    let meta: Value =
                        serde_json::from_reader(std::io::BufReader::new(file.take(META_BYTES)))
                            .ok()?;
                    meta["toolUseId"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                })
            };
            if let Some(call) = &call {
                found.entry(call.clone()).or_insert(path);
            }
            self.metas.insert(name, (stamp, call));
        }
        found
    }
    pub(crate) fn discover(&mut self, root: &Path, parent: &Path) -> bool {
        let found = self.directory(root, parent);
        let changed = found != self.children;
        self.children = found;
        changed
    }
    #[cfg(test)]
    fn scan(&mut self, root: &Path, cwd: &str, session: &str, imported: bool) -> bool {
        // These tests exercise the helper cursor. The native consumer is
        // already at its own committed position, as after a caught-up visit.
        let (dev, ino, end) = boundary(root, cwd, session).unwrap_or_default();
        let mut request = ProviderRead {
            helpers: true,
            parent: imported,
            visit: Visit {
                native: session.into(),
                expected: 0,
                bound_at: 0,
                owner: None,
                final_read: None,
                actions: Vec::new(),
                eof: false,
                cursor: Cursor {
                    device: dev,
                    inode: ino,
                    offset: end,
                    ..Default::default()
                },
            },
        };
        self.read_visit(root, cwd, &mut request, 0).unwrap_or(false)
    }
    pub(crate) fn apply(&self, cell: &mut Value, imported: bool, turn: Option<u64>) {
        let id = cell["id"].as_str().unwrap_or("").to_owned();
        let missed = turn
            .zip(self.recovered_through)
            .is_some_and(|(t, last)| t <= last)
            && cell["status"] == "running";
        if (imported || missed)
            && self.available
            && let Some(parent) = self.parent.cells.get(&id)
            && (imported || parent["status"] != "running")
        {
            *cell = helper_cells::shown(parent, &self.children);
            return;
        }
        let child = self
            .children
            .get(&id)
            .or_else(|| self.children.get(cell["agent_id"].as_str().unwrap_or("")));
        if let Some(path) = child
            && cell["agent_id"] == ""
            && let Some(agent) = Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_prefix("agent-"))
        {
            cell["agent_id"] = json!(agent);
        }
        cell["transcript_path"] = json!(child.map(String::as_str).unwrap_or(""));
        if let Some(lines) = cell["lines"].as_array_mut() {
            lines.retain(|line| line["label"] != "Transcript");
            if let Some(path) = child {
                lines.push(json!({"label":"Transcript","text":path,"kind":"muted"}));
            }
        }
    }
}

/// A live turn may refresh once per interval. Its transition to idle has
/// exactly one outstanding final refresh, including when a scan is in flight.
#[derive(Default)]
pub struct RefreshClock {
    live: bool,
    final_due: bool,
    checked: Option<Instant>,
}
impl RefreshClock {
    pub fn due(&mut self, live: bool, now: Instant) -> Option<Instant> {
        if self.live && !live {
            self.final_due = true;
        }
        self.live = live;
        if self.final_due {
            return Some(now);
        }
        live.then(|| self.checked.map_or(now, |t| t + Duration::from_secs(1)))
    }
    pub fn finish_later(&mut self) {
        self.final_due = true;
    }
    pub fn started(&mut self, now: Instant) {
        self.final_due = false;
        self.checked = Some(now);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "helper_source_tests.rs"]
mod tests;

use clarp_kernel::provider_tasks::{Cursor, Evidence, RECORD_LIMIT, Visit};

const VISIT_BYTES: u64 = 256 * 1024;
use clarp_kernel::provider_tasks::MAX_ACTIONS as VISIT_ACTIONS;
#[derive(Default)]
struct ProviderReader {
    lines: crate::native_lines::Lines,
    consumed: u64,
    // A record may contain more actions than one journal batch. A crash
    // restarts at its beginning and skips the already committed actions.
    pending: Option<(u64, Vec<Evidence>)>,
    saved: Cursor,
}

impl ProviderReader {
    fn read(&mut self, bytes: &[u8], start: u64, project: &str, visit: &mut Visit, now: i64) {
        if self.saved != visit.cursor {
            *self = Self {
                consumed: visit.cursor.offset,
                saved: visit.cursor.clone(),
                ..Default::default()
            };
            self.lines.discard = visit.cursor.discarding;
        }
        if let Some((end, actions)) = &self.pending {
            let n = visit.cursor.action_offset.min(actions.len());
            visit
                .actions
                .extend(actions.iter().skip(n).take(VISIT_ACTIONS).cloned());
            visit.cursor.action_offset = n + visit.actions.len();
            if visit.cursor.action_offset == actions.len() {
                visit.cursor.offset = *end;
                visit.cursor.action_offset = 0;
                self.pending = None;
            }
        }
        if self.pending.is_none() && visit.actions.len() < VISIT_ACTIONS && self.consumed >= start {
            let from = (self.consumed - start).min(bytes.len() as u64) as usize;
            let used = self.lines.feed(
                &bytes[from..],
                start + from as u64,
                RECORD_LIMIT,
                |line, end| {
                    let actions =
                        serde_json::from_slice(line)
                            .ok()
                            .map_or_else(Vec::new, |value| {
                                clarp_kernel::provider_tasks::parse_actions(
                                    &visit.native,
                                    project,
                                    &value,
                                    now,
                                )
                            });
                    let n = visit.cursor.action_offset.min(actions.len());
                    let take = (actions.len() - n).min(VISIT_ACTIONS - visit.actions.len());
                    visit
                        .actions
                        .extend(actions.iter().skip(n).take(take).cloned());
                    if n + take < actions.len() {
                        self.pending = Some((end, actions));
                        visit.cursor.action_offset = n + take;
                        visit.cursor.offset = end - line.len() as u64;
                        return false;
                    }
                    visit.cursor.offset = end;
                    visit.cursor.action_offset = 0;
                    visit.actions.len() < VISIT_ACTIONS
                },
            );
            self.consumed += used as u64;
            if self.lines.discard || self.lines.fragment.is_empty() && self.pending.is_none() {
                visit.cursor.offset = self.consumed;
            }
            visit.cursor.discarding = self.lines.discard;
        }
        self.saved = visit.cursor.clone();
    }
}
pub(crate) struct ProviderRead {
    pub visit: Visit,

    pub helpers: bool,
    pub parent: bool,
}
impl HelperSource {
    pub(crate) fn has_uncommitted_bytes(&self, cursor: &Cursor) -> bool {
        self.provider.consumed > cursor.offset || self.provider.pending.is_some()
    }

    /// The on-disk position may lag the in-memory reader by a partial line.
    /// Read only the missing window and hand its shared slice to each cursor.
    pub(crate) fn read_visit(
        &mut self,
        root: &Path,
        cwd: &str,
        request: &mut ProviderRead,
        now: i64,
    ) -> io::Result<bool> {
        let v = &mut request.visit;
        if !clarp_kernel::native_session_name(&v.native) {
            return Err(io::Error::other("invalid native session"));
        }
        let named = root
            .join(clarp_backend::past::claude_project(cwd))
            .join(format!("{}.jsonl", v.native));
        #[cfg(test)]
        {
            self.io_counts[0] += 1;
        }
        let meta = match std::fs::metadata(&named) {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => {
                return Err(io::Error::other(
                    "provider transcript is not a regular file",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                v.eof = true;
                let changed = self.available;
                self.available = false;
                self.parent_path = None;
                self.children.clear();
                self.metas.clear();
                return Ok(changed);
            }
            Err(e) => return Err(e),
        };
        let stamp = Stamp::from(&meta);
        // On an unchanged visit the one stat above suffices. Resolve a new
        // file identity or changed contents through the backend store rule.
        let (store, path) = match self.parent_path.as_ref() {
            Some((old, store, path)) if *old == stamp => (store.clone(), path.clone()),
            _ => {
                let (store, path) = session_source(root, cwd, &v.native)?
                    .ok_or_else(|| io::Error::other("provider parent disappeared"))?;
                self.parent_path = Some((stamp, store.clone(), path.clone()));
                (store, path)
            }
        };
        let changed = request.helpers && (self.discover(&store, &path) || !self.available);
        self.available = true;
        if v.final_read
            .as_ref()
            .is_some_and(|end| end.device != stamp.device || end.inode != stamp.inode)
        {
            v.eof = true;
            return Ok(changed);
        }
        if v.cursor.device != stamp.device
            || v.cursor.inode != stamp.inode
            || v.cursor.offset > stamp.bytes
            || self.provider.saved == v.cursor && self.provider.consumed > stamp.bytes
        {
            v.cursor = Cursor {
                device: stamp.device,
                inode: stamp.inode,
                ..Default::default()
            };
            self.provider = ProviderReader::default();
        }
        if self.parent.stamp.is_some_and(|old| {
            old.device != stamp.device
                || old.inode != stamp.inode
                || self.parent.offset > stamp.bytes
                || old.bytes == stamp.bytes && old != stamp
        }) {
            self.parent = Parent {
                changed: true,
                ..Default::default()
            };
        }
        let end = v
            .final_read
            .as_ref()
            .map_or(stamp.bytes, |bound| bound.end.min(stamp.bytes));
        let next = if self.provider.saved == v.cursor {
            self.provider.consumed
        } else {
            v.cursor.offset
        };
        let start = if request.parent {
            next.min(self.parent.offset)
        } else {
            next
        };
        let mut bytes = Vec::new();
        if start < end {
            let mut file = open_parent(&store, &path)?;
            let m = file.metadata()?;
            if !m.is_file() || m.dev() != stamp.device || m.ino() != stamp.inode {
                return Err(io::Error::other("provider parent changed"));
            }
            file.seek(SeekFrom::Start(start))?;
            file.take((end - start).min(VISIT_BYTES))
                .read_to_end(&mut bytes)?;
            // Replacement or truncation during the read invalidates the evidence.
            let latest = std::fs::metadata(&named)?;
            if latest.dev() != stamp.device
                || latest.ino() != stamp.inode
                || latest.len() < start + bytes.len() as u64
            {
                return Err(io::Error::other("provider parent changed while read"));
            }
            #[cfg(test)]
            {
                self.io_counts[1] += bytes.len();
            }
        }
        self.parent.changed = false;
        if request.parent
            && self.parent.offset >= start
            && self.parent.offset < start + bytes.len() as u64
        {
            let at = (self.parent.offset - start) as usize;
            let _consumed = self.parent.consume(&bytes[at..]);
            #[cfg(test)]
            {
                self.counts[2] += _consumed;
            }
            self.parent.stamp = Some(stamp);
        }
        let project = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            .unwrap_or("");
        // If the helper reader trails the durable job cursor by a full
        // window, it alone consumes this window; don't move the job cursor.
        if next <= start + bytes.len() as u64 {
            self.provider.read(&bytes, start, project, v, now);
            if !clarp_kernel::provider_tasks::valid_id(&v.native) {
                v.actions.clear();
            }
        }
        v.eof = self.provider.pending.is_none()
            && self.provider.consumed >= end
            && (!request.parent || self.parent.offset >= end);
        if v.final_read.is_some() && v.eof {
            v.cursor.offset = end;
            v.cursor.action_offset = 0;
        }
        Ok(changed || self.parent.changed)
    }
}

/// Resolve this session in the agent's own project under the provider store.
fn session_source(root: &Path, cwd: &str, session: &str) -> io::Result<Option<(PathBuf, PathBuf)>> {
    let path = clarp_backend::past::claude_source(root, cwd, session, false)
        .map_err(|_| io::Error::other("provider parent outside its store"))?;
    path.map(|path| root.canonicalize().map(|store| (store, path)))
        .transpose()
}

fn open_parent(store: &Path, path: &Path) -> io::Result<File> {
    let relative = path
        .strip_prefix(store)
        .ok()
        .and_then(Path::to_str)
        .ok_or_else(|| io::Error::other("invalid provider path"))?;
    open_beneath(store, relative, false)
        .map(|(_, file)| file)
        .map_err(|_| io::Error::other("provider parent unavailable"))
}

pub(crate) fn boundary(root: &Path, cwd: &str, session: &str) -> io::Result<(u64, u64, u64)> {
    let Some((store, path)) = session_source(root, cwd, session)? else {
        return Ok((0, 0, 0));
    };
    let m = open_parent(&store, &path)?.metadata()?;
    if !m.is_file() {
        return Err(io::Error::other("provider parent is not a file"));
    }
    Ok((m.dev(), m.ino(), m.len()))
}
