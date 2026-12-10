//! Startup reconciliation loop, symlink repair, shelf link syncing, and HTTP routes.

use super::*;

/// Reconciles the shipped skill tree at every start of the Host that keeps the tools (issue
/// 935), beside the start rather than before it is done. The lock over the tools' links is taken
/// here, before the start is done, so every `GET` and `POST /managed-skills` (held at the door
/// until then) comes after the reconciliation and none runs beside it: one writer at a time.
/// Nothing here touches the disk: whether this Host keeps the tools is its configuration, and
/// where the shelf is (paths resolved link by link) is found beside the start, with the rest.
/// Until the links have moved, a turn reads the release before's skills, which install-host
/// keeps while a link leads into it (`linked_releases`). A reconciliation that could not put
/// every link in place, or could not list every folder, is tried again, the lock let go in
/// between, until it has.
pub async fn at_start(app: &App) {
    if !keeps(&app.config) {
        return;
    }
    let mut steps = Steps::from(std::time::Instant::now());
    let held = app.skill_links.clone().lock_owned().await;
    steps.mark("lock");
    tokio::spawn(keep_reconciling(app.clone(), held, steps));
}

/// How long each step of one reconciliation took, by the monotonic clock, for its journal line
/// (issue 935): where a slow one spent its time, on an ordinary start.
pub(super) struct Steps {
    began: Option<std::time::Instant>,
    last: std::time::Instant,
    said: Vec<(&'static str, std::time::Duration)>,
}

impl Steps {
    fn from(began: std::time::Instant) -> Self {
        Self {
            began: Some(began),
            last: began,
            said: Vec::new(),
        }
    }

    /// Marks that are kept nowhere.
    pub(super) fn none() -> Self {
        Self {
            began: None,
            last: std::time::Instant::now(),
            said: Vec::new(),
        }
    }

    pub(super) fn mark(&mut self, step: &'static str) {
        if self.began.is_none() {
            return;
        }
        let now = std::time::Instant::now();
        self.said.push((step, now - self.last));
        self.last = now;
    }

    /// The whole, from the first mark's beginning, in ms.
    fn ms(&self) -> u128 {
        self.began
            .map_or(0, |began| (self.last - began).as_millis())
    }

    /// `shelf=0.1 lock=0.0 ...`: each step in ms.
    fn words(&self) -> String {
        let said: Vec<String> = self
            .said
            .iter()
            .map(|(step, took)| format!("{step}={:.1}", took.as_secs_f64() * 1000.0))
            .collect();
        said.join(" ")
    }
}

/// Why a reconciliation was not done.
enum NotReconciled {
    /// The release's manifest cannot be read: no try again changes that.
    Manifest,
    Disk(io::Error),
}

/// What one reconciliation did.
#[derive(Default)]
struct Reconciled {
    linked: usize,
    unlinked: usize,
    /// Each skill whose links could not be put right, and why.
    failed: Vec<String>,
    releases: usize,
}

async fn keep_reconciling(app: App, mut held: tokio::sync::OwnedMutexGuard<()>, mut steps: Steps) {
    let mut again = std::time::Duration::from_secs(1);
    let mut first = true;
    loop {
        let work = app.clone();
        let (done, mut steps_done) = tokio::task::spawn_blocking(move || {
            steps.mark("enter");
            // The tests hold the reconciliation here, before anything of it touches the disk,
            // while the file named exists (issue 935).
            #[cfg(debug_assertions)]
            if let Some(hold) = std::env::var_os("CLARP_TEST_SKILLS_HELD_WHILE") {
                while Path::new(&hold).exists() {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                steps.mark("held");
            }
            let config = &work.config;
            let Some(shelf) = Shelf::of(config) else {
                return (Ok(Reconciled::default()), steps);
            };
            steps.mark("shelf");
            let path = config.data_dir.join("install.json");
            let seed = config.skills_chosen_before.as_deref();
            let done = shelf.reconcile(&path, seed, &mut steps);
            (done, steps)
        })
        .await
        .unwrap_or_else(|panic| {
            let why = io::Error::other(panic.to_string());
            (Err(NotReconciled::Disk(why)), Steps::none())
        });
        drop(held);
        steps_done.mark("back");
        let (ms, marks) = (steps_done.ms(), steps_done.words());
        match done {
            Ok(done) if done.failed.is_empty() => {
                eprintln!(
                    "clarp-host: skills reconciled in {ms} ms: {} links put in place, {} taken \
                     away; the links lead into {} releases; steps ms: {marks}",
                    done.linked, done.unlinked, done.releases
                );
                return;
            }
            Ok(done) => {
                // Why each could not be is said at the first try; a try again says how many.
                if first {
                    for why in &done.failed {
                        eprintln!("clarp-host: a skill could not be linked: {why}");
                    }
                }
                eprintln!(
                    "clarp-host: the skills were reconciled in part in {ms} ms: {} could not be \
                     put right, tried again in {} s; steps ms: {marks}",
                    done.failed.len(),
                    again.as_secs()
                );
            }
            Err(NotReconciled::Manifest) => {
                eprintln!(
                    "clarp-host: the skills were not reconciled: {}",
                    rules::UNAVAILABLE
                );
                return;
            }
            Err(NotReconciled::Disk(error)) => eprintln!(
                "clarp-host: the skills were not reconciled: {error}; tried again in {} s; steps \
                 ms: {marks}",
                again.as_secs()
            ),
        }
        first = false;
        tokio::time::sleep(again).await;
        again = (again * 2).min(std::time::Duration::from_secs(300));
        steps = Steps::from(std::time::Instant::now());
        held = app.skill_links.clone().lock_owned().await;
        steps.mark("lock");
    }
}

/// Summary returned by an explicit `clarp-admin skills repair-links` run (issue 911).
pub(crate) struct RepairSummary {
    pub managed: bool,
    pub linked: usize,
    pub unlinked: usize,
    pub releases: usize,
    pub failed: Vec<String>,
}

/// Runs one managed-skills reconciliation pass under `app.skill_links` (issue 911).
pub(crate) async fn repair_links(app: &App) -> Result<RepairSummary, String> {
    let held = app.skill_links.clone().lock_owned().await;
    let config = app.config.clone();
    let result = tokio::task::spawn_blocking(move || {
        let Some(shelf) = Shelf::of(&config) else {
            return Ok(RepairSummary {
                managed: false,
                linked: 0,
                unlinked: 0,
                releases: 0,
                failed: Vec::new(),
            });
        };
        let path = config.data_dir.join("install.json");
        let seed = config.skills_chosen_before.as_deref();
        let mut steps = Steps::none();
        match shelf.reconcile(&path, seed, &mut steps) {
            Ok(done) => Ok(RepairSummary {
                managed: true,
                linked: done.linked,
                unlinked: done.unlinked,
                releases: done.releases,
                failed: done.failed,
            }),
            Err(NotReconciled::Manifest) => Err(rules::UNAVAILABLE.to_string()),
            Err(NotReconciled::Disk(error)) => Err(error.to_string()),
        }
    })
    .await
    .map_err(|panic| panic.to_string())?;
    drop(held);
    result
}

impl Shelf {
    /// One reconciliation of the tools' links with the release's on-list, under the lock.
    ///
    /// Before a link is changed, the install record names every release a link may lead into
    /// while the links move (those named before, those the links lead into now, and this one),
    /// durably; once they have moved, it names exactly those they lead into, where every folder
    /// could be listed, and otherwise keeps naming every one it named. So no reconciliation cut
    /// off, failed or half seen leaves install-host free to take away a release a link needs.
    fn reconcile(
        &self,
        path: &Path,
        seed: Option<&Path>,
        steps: &mut Steps,
    ) -> Result<Reconciled, NotReconciled> {
        let items = self.items().map_err(|Malformed| NotReconciled::Manifest)?;
        steps.mark("manifest");
        let mut state = InstallState::load(path, seed).map_err(NotReconciled::Disk)?;
        let mut found = on_path;
        state.skills =
            rules::enrolled_with(&state.skills_on, &state.skills_off, &items, &mut found)
                .map_err(|Malformed| NotReconciled::Manifest)?;
        steps.mark("choices");
        let roots = self.written_roots();

        // Include links left by old releases even when they are absent from the previous
        // on-list. Link ownership is checked before any of them can be removed.
        let mut candidates: BTreeSet<String> = state.skills.iter().cloned().collect();
        for root in &roots {
            candidates.extend(self.links_in(*root).unwrap_or_default());
        }
        steps.mark("roots");
        let (now, unlisted) = self.linked_releases(&roots);
        steps.mark("before");
        self.intend(&mut state, path, now, unlisted.is_empty())
            .map_err(NotReconciled::Disk)?;
        steps.mark("intent");
        let mut done = Reconciled::default();
        for skill in candidates {
            let active = state.skills.contains(&skill) && self.has_source(&skill);
            let acts: Vec<(Root, Act)> = roots
                .iter()
                .map(|root| {
                    let (link, stale) = self.link_info(*root, &skill);
                    (*root, rules::at_start_for(link, active, stale))
                })
                .collect();
            match self.apply(&skill, &acts) {
                Ok(_) => {
                    for (_, act) in &acts {
                        match act {
                            Act::Link => done.linked += 1,
                            Act::Unlink => done.unlinked += 1,
                            Act::Leave => {}
                        }
                    }
                }
                Err(error) => done.failed.push(format!("{skill}: {error}")),
            }
        }
        steps.mark("links");
        let unflushed = self.flush_folders(&roots);
        steps.mark("folders");
        let (after, unlisted) = self.linked_releases(&roots);
        let whole = unlisted.is_empty() && unflushed.is_empty();
        state.linked_releases = settled(state.linked_releases.as_deref(), after, whole);
        done.failed.extend(unlisted);
        done.failed.extend(unflushed);
        done.releases = state.linked_releases.as_ref().map_or(0, Vec::len);
        steps.mark("scan");
        // The tests hold the reconciliation here, its links moved and its record not yet
        // settled, while the file named exists (issue 935).
        #[cfg(debug_assertions)]
        if let Some(hold) = std::env::var_os("CLARP_TEST_SKILLS_SAVE_HELD_WHILE") {
            while Path::new(&hold).exists() {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        state
            .keep_marked(path, steps)
            .map_err(|not| NotReconciled::Disk(not.error))?;
        Ok(done)
    }

    /// This release's folder, resolved: the one its links lead into.
    fn own_release(&self) -> Option<String> {
        self.tree.parent().map(text)
    }

    /// Makes the record name, durably and before a link is changed, every release a link may
    /// lead into while they move: those it named, `also` (where the links lead now), and this
    /// release. A record that names none, as not known, stays so unless `also` is whole: then
    /// install-host keeps every release meanwhile. Written only when that adds one; where it
    /// adds none, the record's folder is flushed all the same, so that a record an earlier try
    /// put in place without flushing it is on the disk before a link moves.
    pub(super) fn intend(
        &self,
        state: &mut InstallState,
        path: &Path,
        also: Vec<String>,
        whole: bool,
    ) -> io::Result<()> {
        let flushed = || sync_dir(path.parent().unwrap_or(Path::new(".")));
        let Some(before) = state
            .linked_releases
            .clone()
            .or_else(|| whole.then(Vec::new))
        else {
            return flushed();
        };
        let mut all: BTreeSet<String> = before.into_iter().collect();
        all.extend(also);
        all.extend(self.own_release());
        let all: Vec<String> = all.into_iter().collect();
        if state.linked_releases.as_ref() == Some(&all) {
            return flushed();
        }
        state.linked_releases = Some(all);
        state.keep(path)?;
        Ok(())
    }

    /// The names of the links in a tool's folder; a folder that is not there has none.
    fn links_in(&self, root: Root) -> io::Result<Vec<String>> {
        let entries = match std::fs::read_dir(self.folder(root)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_symlink()
                && let Ok(name) = entry.file_name().into_string()
            {
                names.push(name);
            }
        }
        Ok(names)
    }

    /// The releases of Clarp the links in the tools' folders lead into now, resolved: this
    /// release's and any other a link of Clarp's still reads its skill from, and why any folder
    /// could not be listed, or any link in it read (then some may be missing).
    pub(super) fn linked_releases(&self, roots: &[Root]) -> (Vec<String>, Vec<String>) {
        let mut releases = BTreeSet::new();
        let mut unlisted = Vec::new();
        for root in roots {
            let names = match self.links_in(*root) {
                Ok(names) => names,
                Err(error) => {
                    let folder = self.folder(*root).display();
                    unlisted.push(format!(
                        "the links in {folder} could not be listed: {error}"
                    ));
                    continue;
                }
            };
            for skill in names {
                // A link listed that cannot be looked at or followed (a folder that may be
                // listed but not searched) may lead into any release: not listed, then.
                match self.release_of(*root, &skill) {
                    Ok(Some(release)) => {
                        releases.insert(release);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let place = self.place(*root, &skill);
                        let place = place.display();
                        unlisted.push(format!("the link {place} could not be read: {error}"));
                    }
                }
            }
        }
        (releases.into_iter().collect(), unlisted)
    }
}

/// What the record names once the links have moved: exactly the releases they lead into where
/// every folder could be listed, else every release it named before as well (still none, as
/// not known, where it named none).
pub(super) fn settled(before: Option<&[String]>, after: Vec<String>, whole: bool) -> Option<Vec<String>> {
    if whole {
        return Some(after);
    }
    let mut all: BTreeSet<String> = before?.iter().cloned().collect();
    all.extend(after);
    Some(all.into_iter().collect())
}

/// Whether this Host keeps the machine's tools' skills: what lists `managed_skills`.
pub fn keeps(config: &Config) -> bool {
    config.accounts != Accounts::Follow && config.skills.as_deref().is_some_and(Path::is_dir)
}

pub fn routes() -> Router<App> {
    Router::new().route("/managed-skills", get(list).post(change))
}
