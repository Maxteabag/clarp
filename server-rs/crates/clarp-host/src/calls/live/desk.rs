use std::collections::HashSet;
use std::sync::PoisonError;

use clarp_kernel::live_session::Book;
use clarp_kernel::rings;
use serde_json::json;

use crate::agent::Unavailable;
use crate::calls::{Desk, RINGS, RINGS_KEPT, TAKING_KEPT};
use crate::edge::App;

use super::{
    CachedTaking, NAMES_READ, OnRing, Running, SESSION_ENDS_WITHIN, Shelf, androids,
    dir_stamp_cacheable, profile_file_stamp,
};

impl Desk {
    /// The agents that take the user's calls live, by their sessions: what an app's list of
    /// agents says of each (`call_mode`). Those known to are kept, so that a profile that
    /// cannot be read for a moment does not turn a live call into an ordinary one.
    pub async fn taking(&self, app: &App) -> (HashSet<String>, HashSet<String>) {
        let known = {
            let mut held = self.books.lock().await;
            let Ok(books) = Self::read(&mut held, app).await else {
                return Default::default();
            };
            books.taking.clone()
        };
        let root = app.config.data_dir.join("agent-live").join("profiles");
        let cached_candidate = {
            let guard = self
                .taking_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard
                .as_ref()
                .filter(|entry| entry.root == root && entry.known == known)
                .map(|entry| {
                    (
                        entry.root_stamp,
                        entry.files.clone(),
                        entry.takes.clone(),
                        entry.available.clone(),
                    )
                })
        };
        let root_scan = root.clone();
        let known_scan = known.clone();
        let scanned = tokio::task::spawn_blocking(move || {
            let root_stamp = dir_stamp_cacheable(&root_scan);
            if let (Some(rs), Some((cached_rs, cached_files, takes, available))) =
                (root_stamp, cached_candidate)
                && rs == cached_rs
                && cached_files
                    .iter()
                    .all(|(path, stamp)| profile_file_stamp(path) == Some(*stamp))
            {
                return (takes, available, None, None);
            }
            let shelf = Shelf::at(root_scan.clone(), known_scan.clone());
            let taking = shelf.taking(false);
            let to_keep = shelf.to_keep();
            let takes: HashSet<String> = taking
                .takes
                .map_or_else(|_| Default::default(), |takes| takes.into_keys().collect());
            let available: HashSet<String> = taking.available.into_keys().collect();
            let cache_entry = if to_keep.is_none()
                && let Some(rs) = root_stamp
            {
                let files = if rs.is_some() {
                    std::fs::read_dir(&root_scan).ok().and_then(|entries| {
                        let mut list = Vec::new();
                        for entry in entries.take(NAMES_READ) {
                            let entry = entry.ok()?;
                            if !entry.file_type().ok()?.is_dir() {
                                return None;
                            }
                            let path = entry.path().join("profile.json");
                            let stamp = profile_file_stamp(&path)?;
                            list.push((path, stamp));
                        }
                        Some(list)
                    })
                } else {
                    Some(Vec::new())
                };
                files
                    .filter(|_| dir_stamp_cacheable(&root_scan) == Some(rs))
                    .map(|files| CachedTaking {
                        root: root_scan,
                        known: known_scan,
                        root_stamp: rs,
                        files,
                        takes: takes.clone(),
                        available: available.clone(),
                    })
            } else {
                None
            };
            (takes, available, to_keep, cache_entry)
        })
        .await;
        let Ok((takes, available, to_keep, cache_entry)) = scanned else {
            return Default::default();
        };
        if let Some(keep) = to_keep {
            let kept = serde_json::to_vec(&json!(keep)).unwrap_or_default();
            let name = TAKING_KEPT.to_string();
            let mut held = self.books.lock().await;
            if let Ok(books) = Self::read(&mut held, app).await
                && app.fleet.keep(RINGS, name, Some(kept)).await.is_ok()
            {
                books.taking = Some(keep);
                *self
                    .taking_cache
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = None;
            }
        } else if let Some(entry) = cache_entry {
            *self
                .taking_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(entry);
        }
        (takes, available)
    }

    /// Whether a client may be told of the ring of this id: a live ring only a phone that
    /// can hold one, a call the user started only its own phone. A ring that is not kept
    /// any more is nobody's secret.
    pub async fn shows(&self, app: &App, ring_id: &str, principal: &str) -> bool {
        let mut held = self.books.lock().await;
        let Ok(books) = Self::read(&mut held, app).await else {
            return true;
        };
        let Some(ring) = books
            .rings
            .rings()
            .iter()
            .find(|ring| ring.ring_id == ring_id)
        else {
            return true;
        };
        let directory = app.fleet.directory();
        let shelf = Shelf::of(app, None);
        let androids = androids(&directory);
        let paired = |principal: &str| directory.can_receive(principal);
        let world = rings::World {
            profiles: &shelf,
            android: &androids,
            opening: None,
            can_push_android: app.android.configured(),
            device_ok: &paired,
            host_id: &app.server_id,
            has_key: true,
            runs_tools: true,
            live_model: app.config.live_model,
            live_model_min_client: &app.config.live_model_min_client,
        };
        books.rings.sees(ring, principal, &world)
    }

    /// One step of a session: its ring is written on under the desk's lock, and kept where
    /// it changed, before anything of the step is told to either side.
    pub(in crate::calls) async fn step<T>(
        &self,
        app: &App,
        call: (&str, i64),
        act: impl FnOnce(&mut dyn Book) -> T,
    ) -> Result<T, Unavailable> {
        self.step_with_gen(app, call, act)
            .await
            .map(|(done, _)| done)
    }

    pub(super) async fn step_with_gen<T>(
        &self,
        app: &App,
        call: (&str, i64),
        act: impl FnOnce(&mut dyn Book) -> T,
    ) -> Result<(T, u64), Unavailable> {
        let mut held = self.books.lock().await;
        let books = Self::read(&mut held, app).await?;
        let mut book = OnRing {
            rings: &mut books.rings,
            call,
            out: rings::Effects::default(),
        };
        let done = act(&mut book);
        if book.out.changed.rings {
            let kept = serde_json::to_vec(books.rings.rings()).unwrap_or_default();
            app.fleet
                .keep(RINGS, RINGS_KEPT.to_string(), Some(kept))
                .await?;
            self.bump_rings_generation();
        }
        let generation = self.rings_generation();
        Ok((done, generation))
    }

    /// A phone takes the socket of a live call: one phone holds one. `false`: it holds one
    /// already.
    pub(crate) async fn claim_voice(&self, app: &App, principal: &str) -> bool {
        let mut held = self.books.lock().await;
        match Self::read(&mut held, app).await {
            Ok(books) => books.voices.insert(principal.to_string()),
            Err(_) => false,
        }
    }

    pub(crate) async fn release_voice(&self, principal: &str) {
        if let Some(books) = self.books.lock().await.as_mut() {
            books.voices.remove(principal);
        }
    }

    /// A session begins: from now on a request that ends its call tells it so.
    pub(super) async fn began(&self, call_id: &str, running: Running) {
        if let Some(books) = self.books.lock().await.as_mut() {
            books.sessions.insert(call_id.to_string(), running);
        }
    }

    pub(super) async fn ended(&self, call_id: &str) {
        if let Some(books) = self.books.lock().await.as_mut() {
            books.sessions.remove(call_id);
        }
    }

    /// Whether the session of a call is over, waited for no longer than a switch waits. A
    /// call that never had a session has none to end.
    pub(super) async fn settled(&self, call_id: &str) -> bool {
        let over = {
            let held = self.books.lock().await;
            let running = held.as_ref().and_then(|books| books.sessions.get(call_id));
            running.map(|running| running.over.clone())
        };
        let Some(mut over) = over else {
            return true;
        };
        let ended = async {
            while !*over.borrow() {
                if over.changed().await.is_err() {
                    break;
                }
            }
        };
        tokio::time::timeout(SESSION_ENDS_WITHIN, ended)
            .await
            .is_ok()
    }
}

