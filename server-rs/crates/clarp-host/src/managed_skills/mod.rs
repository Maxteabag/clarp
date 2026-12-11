//! The skills this Host keeps installed for its agents' tools (`GET` and `POST
//! /managed-skills`), and the links it puts in place beside its start.
//!
//! The pure rules live in [`clarp_skills`]; this module inspects the disk, asks the domain
//! crate, and applies the planned symlink operations. Managed skills are enabled whenever
//! `--skills <dir>` is configured and exists (unless `--accounts follow` defers to another
//! Host on the machine). Anywhere else it reads no tool's folder, answers the list empty,
//! refuses every change in one sentence and writes nothing, at a request or at its start.

mod reconcile;

pub use reconcile::{at_start, keeps, routes};
pub(crate) use reconcile::repair_links;
use reconcile::Steps;

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use clarp_kernel::recovery::Accounts;
use clarp_skills::{self as rules, Act, At, Facts, Link, Malformed, Root, settled_releases};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{Config, home};
use crate::edge::{ApiError, App};

/// Where this Host's skills come from and where the tools read theirs, as it was started.
pub struct Shelf {
    /// This release's tree of skills, resolved: what a link leads to.
    tree: PathBuf,
    /// The folders other releases of Clarp live in, resolved: this Host's own, and the
    /// releases of the Host that kept the tools before.
    releases: Vec<String>,
    claude: PathBuf,
    codex: PathBuf,
    agy: PathBuf,
}

impl Shelf {
    /// The shelf of a Host that keeps the machine's tools; enabled whenever `--skills <dir>`
    /// is configured and exists (unless this Host explicitly follows another Host on the machine).
    pub fn of(config: &Config) -> Option<Self> {
        if config.accounts == Accounts::Follow {
            return None;
        }
        let raw = config.skills.as_deref()?;
        if !raw.is_dir() {
            return None;
        }
        let tree = resolve(raw);
        let mut releases = Vec::new();
        if let Some(own) = tree.parent().and_then(Path::parent) {
            releases.push(text(own));
        }
        if let Some(other) = &config.skills_other_releases {
            releases.push(text(&resolve(other)));
        }
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
        let codex_home = var("CODEX_HOME").unwrap_or_else(|| home().join(".codex"));
        Some(Self {
            tree,
            releases,
            claude: var("POD_CLAUDE_SKILLS")
                .or_else(|| var("CLARP_CLAUDE_SKILLS"))
                .unwrap_or_else(|| home().join(".claude/skills")),
            codex: var("POD_CODEX_SKILLS")
                .or_else(|| var("CLARP_CODEX_SKILLS"))
                .unwrap_or_else(|| codex_home.join("skills")),
            agy: var("POD_AGY_SKILLS")
                .or_else(|| var("CLARP_AGY_SKILLS"))
                .unwrap_or_else(|| home().join(".gemini/config/skills")),
        })
    }

    fn items(&self) -> Result<Vec<Value>, Malformed> {
        let bytes = std::fs::read(self.tree.join("manifest.json")).ok();
        rules::manifest_noting(bytes.as_deref(), |index, problem| {
            eprintln!("clarp-host: managedSkillsManifestBad item={index} {problem}");
        })
    }

    fn source(&self, skill: &str) -> PathBuf {
        self.tree.join(skill)
    }

    fn has_source(&self, skill: &str) -> bool {
        self.source(skill).join("SKILL.md").is_file()
    }

    fn agy_usable(&self) -> bool {
        let parent_is_dir = self.agy.parent().is_some_and(Path::is_dir);
        rules::agy_usable(parent_is_dir, self.agy.is_symlink(), self.agy.is_dir())
    }

    fn folder(&self, root: Root) -> &Path {
        match root {
            Root::Claude => &self.claude,
            Root::Codex => &self.codex,
            Root::Agy => &self.agy,
        }
    }

    /// The folders read for a row: Claude's and Codex's, and Antigravity's where it is used.
    fn read_roots(&self) -> Vec<Root> {
        let mut roots = vec![Root::Claude, Root::Codex];
        if self.agy_usable() {
            roots.push(Root::Agy);
        }
        roots
    }

    /// The folders a change writes: those read, a folder that is another's written once.
    fn written_roots(&self) -> Vec<Root> {
        let offered: Vec<(Root, String)> = self
            .read_roots()
            .into_iter()
            .map(|root| (root, text(&resolve(self.folder(root)))))
            .collect();
        rules::distinct(&offered)
    }

    fn place(&self, root: Root, skill: &str) -> PathBuf {
        self.folder(root).join(skill)
    }

    fn link(&self, root: Root, skill: &str) -> Link {
        self.link_info(root, skill).0
    }

    fn link_info(&self, root: Root, skill: &str) -> (Link, bool) {
        let place = self.place(root, skill);
        let resolved;
        let at = match std::fs::symlink_metadata(&place) {
            Err(_) => At::Nothing,
            Ok(found) if found.file_type().is_symlink() => {
                resolved = text(&resolve(&place));
                At::Link(&resolved)
            }
            Ok(_) => At::Thing,
        };
        let releases: Vec<&str> = self.releases.iter().map(String::as_str).collect();
        let source = text(&resolve(&self.source(skill)));
        let link = rules::link_state(at, &source, &releases, skill);
        let stale = rules::is_clarp_release_link(skill, at, &releases);
        (link, stale)
    }

    /// How a place stands, given what is there: the kernel's rule.
    fn state_of(&self, at: At, skill: &str) -> Link {
        let source = text(&resolve(&self.source(skill)));
        let releases: Vec<&str> = self.releases.iter().map(String::as_str).collect();
        rules::link_state(at, &source, &releases, skill)
    }

    /// The release a link listed in a tool's folder leads into, for the install record: Some
    /// where it is a link of Clarp's, None where it is not (or is gone), and an error where
    /// that cannot be told, since then it may lead into any release (issue 935). Unlike
    /// `link`, which answers what the apps show, no error here is taken for nothing there.
    fn release_of(&self, root: Root, skill: &str) -> io::Result<Option<String>> {
        let place = self.place(root, skill);
        let found = match std::fs::symlink_metadata(&place) {
            Ok(found) => found,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !found.file_type().is_symlink() {
            return Ok(None);
        }
        let resolved = text(&resolve_checked(&place)?);
        Ok(match self.state_of(At::Link(&resolved), skill) {
            Link::Healthy | Link::Outdated => Path::new(&resolved)
                .parent()
                .and_then(Path::parent)
                .map(text),
            _ => None,
        })
    }

    /// Flushes the folders a change wrote links in, so that the links moved are on the disk
    /// before the record says where they lead; and says each that could not be.
    fn flush_folders(&self, roots: &[Root]) -> Vec<String> {
        let mut unflushed = Vec::new();
        for root in roots {
            let folder = self.folder(*root);
            match sync_dir(folder) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => unflushed.push(format!(
                    "the folder {} could not be flushed: {error}",
                    folder.display()
                )),
                _ => {}
            }
        }
        unflushed
    }

    /// The rows of `GET /managed-skills`.
    fn status(&self, on: &[String], off: &[String]) -> Result<Vec<Value>, Malformed> {
        let roots = self.read_roots();
        let items = self.items()?;
        let on = rules::migrate_renamed_ids(on, &items)?;
        let off = rules::migrate_renamed_ids(off, &items)?;
        let mut rows = Vec::new();
        let mut found = on_path;
        for item in items {
            let skill = rules::skill_id(&item)?;
            let links = roots
                .iter()
                .map(|root| (*root, self.link(*root, &skill)))
                .collect();
            let requirements = rules::requirements(&item, &mut found)?;
            let gated = rules::gated_by_requirements(&item, &skill, &on, &off, requirements.0);
            let active = rules::active_with(&item, &skill, &on, &off, requirements.0);
            let facts = Facts {
                links,
                enabled: active,
                source: self.has_source(&skill),
                requirements,
            };
            rows.push(rules::row_with(&item, &facts, gated));
        }
        Ok(rows)
    }

    /// Does the acts at a skill's places; on a failure puts back what was there, as the
    /// reference does, and says why.
    fn apply(&self, skill: &str, acts: &[(Root, Act)]) -> Result<Undo, std::io::Error> {
        let mut undo = Undo(Vec::new());
        for (root, act) in acts {
            if *act == Act::Leave {
                continue;
            }
            let place = self.place(*root, skill);
            undo.0
                .push((place.clone(), std::fs::read_link(&place).ok()));
            let done = match act {
                Act::Link => std::fs::create_dir_all(self.folder(*root))
                    .and_then(|()| put_link(&place, &self.source(skill))),
                _ if place.is_symlink() => std::fs::remove_file(&place),
                _ => Ok(()),
            };
            if let Err(error) = done {
                undo.run();
                return Err(error);
            }
        }
        Ok(undo)
    }
}

/// What was at the places a change touched, to put back when the change cannot be kept.
struct Undo(Vec<(PathBuf, Option<PathBuf>)>);

impl Undo {
    fn run(&self) {
        for (place, original) in &self.0 {
            let _ = match original {
                None if place.is_symlink() => std::fs::remove_file(place),
                None => Ok(()),
                Some(target) => place
                    .parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| put_link(place, target)),
            };
        }
    }
}

/// Makes `place` a link to `target` in one step: a link beside it, renamed over it.
fn put_link(place: &Path, target: &Path) -> std::io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = place.file_name().map(text_os).unwrap_or_default();
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let beside = place.with_file_name(format!(".{name}.{}.{n}.next", std::process::id()));
    if beside.is_symlink() {
        std::fs::remove_file(&beside)?;
    }
    std::os::unix::fs::symlink(target, &beside)?;
    std::fs::rename(&beside, place).inspect_err(|_| {
        let _ = std::fs::remove_file(&beside);
    })
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn text_os(name: &std::ffi::OsStr) -> String {
    name.to_string_lossy().into_owned()
}

/// A path with every link on it followed as far as it goes, as Python's
/// `Path.resolve(strict=False)` gives it: a part that is not there is kept as written, and a
/// ring of links ends where it is found.
pub fn resolve(path: &Path) -> PathBuf {
    resolve_seen(path, false).unwrap_or_else(|_| path.to_path_buf())
}

/// The same, where a part whose kind or link cannot be read is an error rather than taken as
/// no link: a part that is not there is still kept as written.
fn resolve_checked(path: &Path) -> io::Result<PathBuf> {
    resolve_seen(path, true)
}

fn resolve_seen(path: &Path, checked: bool) -> io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut todo: Vec<std::ffi::OsString> = parts(&absolute);
    todo.reverse();
    let mut done = PathBuf::from("/");
    let mut hops = 0;
    while let Some(part) = todo.pop() {
        match part.to_str() {
            Some(".") => continue,
            Some("..") => {
                done.pop();
                continue;
            }
            _ => {}
        }
        let next = done.join(&part);
        let target = match std::fs::symlink_metadata(&next) {
            Ok(found) if found.file_type().is_symlink() => match std::fs::read_link(&next) {
                Ok(target) => Some(target),
                Err(error) if checked => return Err(error),
                Err(_) => None,
            },
            Ok(_) => None,
            Err(error)
                if checked
                    && !matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
            {
                return Err(error);
            }
            Err(_) => None,
        };
        match target {
            Some(target) if hops < 40 => {
                hops += 1;
                if target.is_absolute() {
                    done = PathBuf::from("/");
                }
                let mut more = parts(&target);
                more.reverse();
                todo.extend(more);
            }
            Some(_) => {
                let mut ring = next;
                for rest in todo.iter().rev() {
                    ring.push(rest);
                }
                return Ok(ring);
            }
            None => done = next,
        }
    }
    Ok(done)
}

/// Flushes a folder's entries (a rename or a link made in it) to the disk.
fn sync_dir(dir: &Path) -> io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

fn parts(path: &Path) -> Vec<std::ffi::OsString> {
    path.components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_os_string()),
            Component::CurDir => Some(".".into()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect()
}

/// Whether a program is found as Python's `shutil.which` finds it: a name with a slash is
/// that file, any other is looked for along this Host's `PATH`.
fn on_path(name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let runs = |path: &Path| {
        std::fs::metadata(path)
            .is_ok_and(|found| !found.is_dir() && found.permissions().mode() & 0o111 != 0)
    };
    if name.contains('/') {
        return runs(Path::new(name));
    }
    let path = std::env::var("PATH").unwrap_or_else(|_| "/bin:/usr/bin".to_owned());
    // An empty part is the directory the Host runs in, as for Python.
    path.split(':').any(|dir| runs(&Path::new(dir).join(name)))
}

/// This Host's install record. The previous Host's file is a read-only seed.
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct InstallState {
    skills: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skills_on: Vec<String>,
    skills_off: Vec<String>,
    /// The releases the links of Clarp's may lead into (issue 935): install-host keeps every one
    /// of them. None where that is not known (a Host from before writes none, and a folder that
    /// could not be listed leaves it unknown); install-host then keeps every release.
    #[serde(skip_serializing_if = "Option::is_none")]
    linked_releases: Option<Vec<String>>,
}

impl InstallState {
    fn load(path: &Path, seed: Option<&Path>) -> io::Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let other = seed
                    .and_then(|file| std::fs::read(file).ok())
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                Ok(Self {
                    skills_on: rules::first_on(other.as_ref()),
                    skills_off: rules::first_off(other.as_ref()),
                    ..Self::default()
                })
            }
            Err(error) => Err(error),
        }
    }

    fn keep(&self, path: &Path) -> Result<(), NotKept> {
        self.keep_marked(path, &mut Steps::none())
    }

    /// The same, its write, flush and rename each marked.
    fn keep_marked(&self, path: &Path, steps: &mut Steps) -> Result<(), NotKept> {
        let unpublished = |error: io::Error| NotKept {
            error,
            published: false,
        };
        let beside = path.with_file_name(format!(".install.json.{}.next", crate::ids::hex(8)));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&beside)
            .map_err(unpublished)?;
        let write = (|| -> io::Result<()> {
            serde_json::to_writer(&mut file, self)?;
            file.write_all(b"\n")?;
            steps.mark("write");
            file.sync_all()?;
            steps.mark("sync");
            std::fs::rename(&beside, path)
        })();
        if let Err(error) = write {
            let _ = std::fs::remove_file(beside);
            return Err(unpublished(error));
        }
        steps.mark("rename");
        // The rename is on the disk only once the folder is: before a link is moved after it,
        // and before the record is taken as said (issue 935). Failing here, the record is in
        // place all the same, and readers see it: published.
        sync_dir(path.parent().unwrap_or(Path::new("."))).map_err(|error| NotKept {
            error,
            published: true,
        })?;
        steps.mark("dirsync");
        Ok(())
    }
}

/// Why the install record could not be kept, and whether it was put in place (published, so
/// read by whoever reads it) all the same, only its folder not flushed.
struct NotKept {
    error: io::Error,
    published: bool,
}

impl From<NotKept> for io::Error {
    fn from(not: NotKept) -> Self {
        not.error
    }
}

fn disk_error(error: io::Error) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

fn refused(code: &str, why: &str) -> Response {
    let told = json!({ "error": why, "code": code });
    (StatusCode::CONFLICT, Json(told)).into_response()
}

fn unavailable() -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, rules::UNAVAILABLE)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

/// Access mode reported by a [`ManagedSkillsPort`] before attempting to toggle a skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkillsAccess {
    KeptElsewhere,
    NotShipped,
    Managed,
}

/// Narrow SOLID port inverting `/managed-skills` from concrete filesystem shelf and install
/// record persistence so routes can be tested in-memory with zero disk I/O.
pub(crate) trait ManagedSkillsPort: Clone + Send + Sync + 'static {
    fn list_skills(&self) -> futures_util::future::BoxFuture<'_, Result<Vec<Value>, ApiError>>;
    fn skills_access(&self) -> SkillsAccess;
    fn toggle_skill(
        &self,
        skill: String,
        enabled: bool,
    ) -> futures_util::future::BoxFuture<'_, Result<Value, ApiError>>;
}

impl ManagedSkillsPort for App {
    fn list_skills(&self) -> futures_util::future::BoxFuture<'_, Result<Vec<Value>, ApiError>> {
        Box::pin(async move { status(self).await })
    }

    fn skills_access(&self) -> SkillsAccess {
        if self.config.accounts == Accounts::Follow {
            SkillsAccess::KeptElsewhere
        } else if Shelf::of(&self.config).is_some() {
            SkillsAccess::Managed
        } else {
            SkillsAccess::NotShipped
        }
    }

    fn toggle_skill(
        &self,
        skill: String,
        enabled: bool,
    ) -> futures_util::future::BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let Some(shelf) = Shelf::of(&self.config) else {
                return Err(ApiError::new(StatusCode::CONFLICT, rules::NOT_SHIPPED_WHY));
            };
            changed(self, shelf, skill, enabled).await
        })
    }
}

/// `GET /managed-skills`: the full status where this Host keeps the tools, else none.
async fn list<P: ManagedSkillsPort>(State(port): State<P>) -> Result<Json<Value>, ApiError> {
    port.list_skills()
        .await
        .map(|rows| Json(json!({ "skills": rows })))
}

/// Returns the resolved managed-skills tree directory when this Host ships one.
pub(crate) fn tree_path(config: &Config) -> Option<PathBuf> {
    Shelf::of(config).map(|shelf| shelf.tree)
}

pub(crate) async fn status(app: &App) -> Result<Vec<Value>, ApiError> {
    let Some(shelf) = Shelf::of(&app.config) else {
        return Ok(Vec::new());
    };
    let _one = app.skill_links.lock().await;
    let path = app.config.data_dir.join("install.json");
    let seed = app.config.skills_chosen_before.clone();
    blocking(move || {
        let state = InstallState::load(&path, seed.as_deref()).map_err(disk_error)?;
        shelf
            .status(&state.skills_on, &state.skills_off)
            .map_err(|Malformed| unavailable())
    })
    .await?
}

/// `POST /managed-skills`: a skill switched on or off, where this Host keeps the tools.
async fn change<P: ManagedSkillsPort>(State(port): State<P>, body: Bytes) -> Response {
    match port.skills_access() {
        SkillsAccess::KeptElsewhere => {
            return refused(rules::KEPT_ELSEWHERE, rules::KEPT_ELSEWHERE_WHY);
        }
        SkillsAccess::NotShipped => {
            return refused(rules::NOT_SHIPPED, rules::NOT_SHIPPED_WHY);
        }
        SkillsAccess::Managed => {}
    }
    let asked: Option<Value> = if body.is_empty() {
        Some(json!({}))
    } else {
        serde_json::from_slice(&body).ok()
    };
    let (skill, enabled) = match rules::asked(asked.as_ref()) {
        Ok(asked) => asked,
        Err(why) => return ApiError::new(StatusCode::BAD_REQUEST, why).into_response(),
    };
    match port.toggle_skill(skill, enabled).await {
        Ok(told) => Json(json!({ "ok": true, "skill": told })).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(crate) fn routes_for<P: ManagedSkillsPort>() -> Router<P> {
    Router::new().route("/managed-skills", get(list::<P>).post(change::<P>))
}

async fn changed(app: &App, shelf: Shelf, skill: String, enabled: bool) -> Result<Value, ApiError> {
    let _one = app.skill_links.lock().await;
    let path = app.config.data_dir.join("install.json");
    let seed = app.config.skills_chosen_before.clone();
    blocking(move || {
        let items = shelf.items().map_err(|Malformed| unavailable())?;
        let skill = rules::resolve_skill_id(&items, &skill).map_err(|Malformed| unavailable())?;
        let item = rules::entry(&items, &skill).map_err(|Malformed| unavailable())?;
        let mut state = InstallState::load(&path, seed.as_deref()).map_err(disk_error)?;
        state.skills_on = rules::migrate_renamed_ids(&state.skills_on, &items)
            .map_err(|Malformed| unavailable())?;
        state.skills_off = rules::migrate_renamed_ids(&state.skills_off, &items)
            .map_err(|Malformed| unavailable())?;
        let roots: Vec<(Root, Link)> = shelf
            .written_roots()
            .into_iter()
            .map(|root| (root, shelf.link(root, &skill)))
            .collect();
        let acts = rules::change(item, &skill, enabled, shelf.has_source(&skill), &roots).map_err(
            |refusal| {
                let words = refusal.words(&|root| text(&shelf.place(root, &skill)));
                ApiError::new(StatusCode::CONFLICT, words)
            },
        )?;
        // The releases a link may lead into are on record before one is changed, the choice
        // only once it is.
        let written = shelf.written_roots();
        let (now, unlisted) = shelf.linked_releases(&written);
        shelf
            .intend(&mut state, &path, now, unlisted.is_empty())
            .map_err(disk_error)?;
        let is_core = item.is_some_and(|entry| entry.get("pack") == Some(&json!("core")));
        state.skills_off = rules::chosen_after(&state.skills_off, &skill, !enabled);
        if !is_core {
            state.skills_on = rules::chosen_after(&state.skills_on, &skill, enabled);
        }
        let mut found = on_path;
        state.skills =
            rules::enrolled_with(&state.skills_on, &state.skills_off, &items, &mut found)
                .map_err(|Malformed| unavailable())?;
        let undo = shelf.apply(&skill, &acts).map_err(disk_error)?;
        let unflushed = shelf.flush_folders(&written);
        let (after, unlisted) = shelf.linked_releases(&written);
        let whole = unlisted.is_empty() && unflushed.is_empty();
        state.linked_releases = settled_releases(state.linked_releases.as_deref(), after, whole);
        match state.keep(&path) {
            Ok(()) => {}
            // Not put in place: the record read is the one before the change, which names
            // every release the links led into, and the links are put back.
            Err(NotKept {
                error,
                published: false,
            }) => {
                undo.run();
                return Err(disk_error(error));
            }
            // Put in place, its folder not flushed: the record read says where the links lead
            // now, and the change stands. Undone, the links would lead into releases it no
            // longer names. Should the disk lose it, the record before it (flushed before any
            // link moved) names every release either way.
            Err(NotKept {
                error,
                published: true,
            }) => eprintln!(
                "clarp-host: a skill was changed and its record saved, and the record's folder \
                 could not be flushed: {error}"
            ),
        }
        Ok(rules::changed(item.unwrap_or(&Value::Null), enabled))
    })
    .await?
}

