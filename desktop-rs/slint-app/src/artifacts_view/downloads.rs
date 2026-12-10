//! Artifact poster decoding, file downloads, and external file/directory opening.

use serde_json::Value;
use clarp_core::tr;

use crate::App;

use super::pictures::settle_pictures;
use super::*;

const POSTER_SIDE: u32 = 960;

thread_local! {
    /// Decoded video posters cached by artifact id (bounded LRU).
    pub(super) static POSTERS: std::cell::RefCell<crate::model_sync::LruCache<String, slint::Image>> =
        std::cell::RefCell::new(crate::model_sync::LruCache::new(64));
    /// Video poster ids currently decoding on the blocking pool.
    static DECODING_POSTERS: std::cell::RefCell<std::collections::HashSet<String>> = std::cell::RefCell::default();
    /// Fetches in flight: (artifact, purpose), and for "open" the file name.
    static FETCHING: std::cell::RefCell<std::collections::HashMap<(String, String), String>> = std::cell::RefCell::default();
}

/// Decodes and downscales a video poster off the UI thread.
fn decode_poster_pixels(bytes: &[u8]) -> Result<slint::SharedPixelBuffer<slint::Rgba8Pixel>, String> {
    let decoded = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
    let decoded = if decoded.width().max(decoded.height()) > POSTER_SIDE {
        decoded.thumbnail(POSTER_SIDE, POSTER_SIDE)
    } else {
        decoded
    };
    let rgba = decoded.into_rgba8();
    Ok(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height()))
}

/// Before a chat's cards are drawn: asks for posters not yet fetched, and
/// takes what has arrived (posters decoded off the UI thread, files saved and opened).
pub fn settle_downloads(app: &App, session: &str) {
    settle_pictures(app);
    let mut posters_to_fetch: Vec<(String, String)> = Vec::new();
    app.engine.borrow().for_each_session_artifact(session, |artifact| {
        if artifact.get("type").and_then(Value::as_str) != Some("video") {
            return;
        }
        let Some(id) = artifact.get("artifact_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        let Some(poster) = artifact.get("thumbnail_url").and_then(Value::as_str).filter(|s| host_path(s).is_some()) else {
            return;
        };
        let wanted = POSTERS.with(|p| !p.borrow().contains_key(id))
            && !FETCHING.with(|f| f.borrow().iter().any(|((k_id, k_purpose), _)| k_id == id && k_purpose == "poster"))
            && !DECODING_POSTERS.with(|d| d.borrow().contains(id));
        if wanted {
            posters_to_fetch.push((id.to_owned(), poster.to_owned()));
        }
    });
    for (id, poster) in posters_to_fetch {
        FETCHING.with(|f| f.borrow_mut().insert((id.clone(), "poster".to_owned()), String::new()));
        app.engine.borrow_mut().fetch_artifact_bytes(&id, "poster", &poster);
    }
    let pending: Vec<((String, String), String)> = FETCHING.with(|f| f.borrow().iter().map(|(k, v)| (k.clone(), v.clone())).collect());
    for ((id, purpose), name) in pending {
        let Some(result) = app.engine.borrow_mut().take_artifact_bytes(&id, &purpose) else { continue };
        FETCHING.with(|f| f.borrow_mut().remove(&(id.clone(), purpose.clone())));
        match (purpose.as_str(), result) {
            ("poster", Ok(bytes)) => {
                if DECODING_POSTERS.with(|d| d.borrow_mut().insert(id.clone())) {
                    let poster_id = id.clone();
                    crate::platform::runtime::handle().spawn_blocking(move || {
                        let decoded = decode_poster_pixels(&bytes);
                        give_back_freed_memory();
                        let landed = slint::invoke_from_event_loop(move || {
                            DECODING_POSTERS.with(|d| d.borrow_mut().remove(&poster_id));
                            match decoded {
                                Ok(buffer) => {
                                    POSTERS.with(|p| p.borrow_mut().insert(poster_id, slint::Image::from_rgba8(buffer)));
                                    if let Some(app) = crate::app() {
                                        app.refresh(&[Change::Updates]);
                                    }
                                }
                                Err(error) => eprintln!("clarp-slint: the poster for {poster_id} is not an image: {error}"),
                            }
                        });
                        if let Err(error) = landed {
                            eprintln!("clarp-slint: dropped a decoded poster: {error}");
                        }
                    });
                }
            }
            ("poster", Err(error)) => eprintln!("clarp-slint: no poster for {id}: {error}"),
            (_, Ok(bytes)) => {
                let said = match save_and_open(&id, &name, &bytes) {
                    Ok(()) => if purpose == "video" {
                        // i18n: artifact card status after opening a video in the computer's player
                        tr!("Opened in your video player")
                    } else {
                        // i18n: artifact card status after opening its file (past participle)
                        tr!("artifact" => "Opened")
                    },
                    // i18n: artifact card status: the file could not be opened; {} is the reason
                    Err(error) => tr!("Couldn't open it: {}", error),
                };
                app.engine.borrow_mut().set_artifact_status(&id, &said);
            }
            // i18n: artifact card status: the file could not be downloaded from the Host; {} is the reason
            (_, Err(error)) => app.engine.borrow_mut().set_artifact_status(&id, &tr!("Couldn't download it: {}", error)),
        }
    }
}

/// Saves a downloaded artifact under the cache (its own folder, its file's
/// own name) and opens it with the desktop's app for it; checks record it
/// to `CLARP_TEST_OPEN_URL` instead.
pub(super) fn save_and_open(id: &str, name: &str, bytes: &[u8]) -> Result<(), String> {
    // i18n: artifact card status after "Couldn't open it:": this computer has no cache folder (lowercase)
    let root = clarp_core::media::cache_dir().ok_or_else(|| tr!("no cache folder"))?;
    let path = clarp_core::links::safe_cache_file_path(&root, "artifacts", id, name, "artifact")?;
    let folder = path.parent().ok_or_else(|| "invalid cache path".to_owned())?;
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    let safe_to_open = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| clarp_core::links::is_safe_openable_artifact(n, bytes));
    // Reveal executable/script/HTML/unknown artifacts in the file manager instead of executing them.
    let target = if safe_to_open { path.as_path() } else { folder };
    #[cfg(any(debug_assertions, feature = "e2e"))]
    if let Some(record) = std::env::var_os("CLARP_TEST_OPEN_URL").filter(|p| !p.is_empty()) {
        use std::io::Write;
        let mut log = std::fs::OpenOptions::new().create(true).append(true).open(record).map_err(|e| e.to_string())?;
        return writeln!(log, "file://{}", target.display()).map_err(|e| e.to_string());
    }
    crate::platform::opener::open(&target.to_string_lossy(), false);
    Ok(())
}

/// Opens an already-cached local artifact file in the system's external app.
/// Only called on explicit user request (never during Next/Prev navigation).
pub(crate) fn open_cached_file_externally(path: &std::path::Path) -> Result<(), String> {
    #[cfg(any(debug_assertions, feature = "e2e"))]
    if let Some(record) = std::env::var_os("CLARP_TEST_OPEN_URL").filter(|p| !p.is_empty()) {
        use std::io::Write;
        let mut log = std::fs::OpenOptions::new().create(true).append(true).open(record).map_err(|e| e.to_string())?;
        return writeln!(log, "file://{}", path.display()).map_err(|e| e.to_string());
    }
    crate::platform::opener::open(&path.to_string_lossy(), false);
    Ok(())
}

/// Explicitly opens a file/video/directory/workflow artifact outside the side
/// panel when the user clicks "Open in external app".
pub(crate) fn open_artifact_externally(app: &App, id: &str) {
    let Some(artifact) = artifact(app, id) else { return };
    match text(&artifact, "type").as_str() {
        "file" => download(app, &artifact, "file"),
        "video" => download(app, &artifact, "video"),
        "directory" => open_directory(app, &artifact),
        "workflow_run" => crate::open_link(&text(&artifact, "run_url")),
        _ => {
            let _ = open_in_browser(app, id);
        }
    }
}

/// Downloads an artifact's file from the Host to open it.
pub(super) fn download(app: &App, artifact: &Value, purpose: &str) {
    let id = text(artifact, "artifact_id");
    let url = text(artifact, "url");
    let Some(path) = host_path(&url) else {
        eprintln!("clarp-slint: not downloading {url}: only the Host's media is fetched");
        return;
    };
    let key = (id.clone(), purpose.to_owned());
    if FETCHING.with(|f| f.borrow().contains_key(&key)) {
        return;
    }
    let name = [text(artifact, "file_name"), text(artifact, "title")].into_iter().find(|n| !n.is_empty()).unwrap_or_default();
    FETCHING.with(|f| f.borrow_mut().insert(key, name));
    // i18n: artifact card status while its file downloads from the Host
    app.engine.borrow_mut().set_artifact_status(&id, &tr!("Downloading…"));
    app.engine.borrow_mut().fetch_artifact_bytes(&id, purpose, path);
}

/// A directory's path stays under its root: relative, no "..".
pub(super) fn relative_ok(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.starts_with('~') && std::path::Path::new(path).components().all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// Opens a directory artifact's folder in the file manager when this
/// desktop shares the Host's files (iOS opens its own file explorer at
/// "@root/path"); else the card says where it is on the Host.
pub(super) fn open_directory(app: &App, artifact: &Value) {
    let id = text(artifact, "artifact_id");
    let relative = text(artifact, "relative_path");
    if !relative_ok(&relative) {
        return;
    }
    let session = text(artifact, "session");
    let base = match text(artifact, "root").as_str() {
        "home" => std::env::var_os("HOME").map(std::path::PathBuf::from),
        _ => app.engine.borrow().roster().find(&session).map(|a| std::path::PathBuf::from(&a.working_directory)).filter(|p| !p.as_os_str().is_empty()),
    };
    let shared = app.engine.borrow().shared_filesystem();
    // Resolved, it must still be under its root: a link inside the folder
    // does not lead out of it.
    let root = base.as_ref().and_then(|b| std::fs::canonicalize(b).ok());
    let local = base
        .as_ref()
        .map(|b| b.join(&relative))
        .filter(|_| shared)
        .and_then(|p| std::fs::canonicalize(p).ok())
        .filter(|p| p.is_dir() && root.as_ref().is_some_and(|r| p.starts_with(r)));
    let Some(folder) = local else {
        // i18n: folder card status, in place of the agent's working folder in a path ("On the Host: the agent's folder/docs")
        let root = if text(artifact, "root") == "home" { "~".to_owned() } else { tr!("the agent's folder") };
        // i18n: folder card status: the folder is only on the Host; {0} is its root ("~" or the agent's folder), {1} the path under it
        app.engine.borrow_mut().set_artifact_status(&id, &tr!("On the Host: {0}/{1}", root, relative));
        return;
    };
    match url::Url::from_file_path(&folder) {
        Ok(url) => {
            crate::profile_view::open_file_url(url.as_str());
            app.engine.borrow_mut().set_artifact_status(&id, "");
        }
        Err(()) => eprintln!("clarp-slint: cannot open {}", folder.display()),
    }
}
