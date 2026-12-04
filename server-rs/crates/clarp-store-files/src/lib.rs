//! Whole files on disk: one file for each name, in a directory named after the first two
//! characters of the name, so that no directory grows without bound.
//!
//! A file is written beside its place under a name nothing reads, forced to disk, moved
//! into place, and the directory is forced to disk after it: when `put` returns, the file is
//! there after a crash, and it is whole. What was being written when the process died stays
//! beside its place, is never read, and is removed when the store is next opened.

use std::collections::HashSet;
use std::fs::{self, File};
#[cfg(not(unix))]
use std::io::Read;
use std::io::{self, ErrorKind, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use clarp_ports::blobs::{BlobEngine, Blobs, is_name, not_a_name};
use clarp_ports::kv::StoreError;

/// How a file that is still being written ends. No name a store takes begins with a dot,
/// and every file in the making does.
const PART: &str = ".part";

#[derive(Debug, Default, Clone, Copy)]
pub struct FileBlobs;

impl FileBlobs {
    pub fn new() -> Self {
        Self
    }
}

/// Returns the sharded on-disk path for a valid blob name beneath `root`.
pub fn blob_path(root: &Path, name: &str) -> Option<PathBuf> {
    if !is_name(name) {
        return None;
    }
    Some(root.join(Directory::shard_prefix(name)).join(name))
}

/// Opens a content-addressed blob file once, verifying it is a regular file of `expected_len`
/// bytes and seeking once to `offset` when non-zero. Returns `Ok(None)` when absent or when the
/// length does not match (so callers can fall back to the `Blobs` trait cleanly).
pub fn open_verified(path: &Path, expected_len: u64, offset: u64) -> io::Result<Option<File>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != expected_len {
        return Ok(None);
    }
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))?;
    }
    Ok(Some(file))
}

/// Reads up to `want` bytes from an already-open blob file starting at `offset` without
/// reopening the file.
pub fn read_range_from_file(file: &mut File, offset: u64, want: usize) -> io::Result<Vec<u8>> {
    if want == 0 {
        return Ok(Vec::new());
    }
    #[cfg(unix)]
    {
        let mut part = vec![0u8; want];
        let mut filled = 0;
        while filled < want {
            match file.read_at(&mut part[filled..], offset + filled as u64) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        part.truncate(filled);
        Ok(part)
    }
    #[cfg(not(unix))]
    {
        let mut part = Vec::with_capacity(want);
        file.seek(SeekFrom::Start(offset))?;
        Read::by_ref(file)
            .take(want as u64)
            .read_to_end(&mut part)?;
        Ok(part)
    }
}

fn failed(what: &Path, error: &io::Error) -> StoreError {
    StoreError(format!("{}: {error}", what.display()))
}

impl BlobEngine for FileBlobs {
    fn name(&self) -> &'static str {
        "files"
    }

    fn open(&self, path: &Path) -> Result<Arc<dyn Blobs>, StoreError> {
        fs::create_dir_all(path).map_err(|error| failed(path, &error))?;
        let store = Directory {
            root: path.to_path_buf(),
            written: AtomicU64::new(0),
            known_shards: RwLock::new(HashSet::new()),
        };
        store.sweep();
        Ok(Arc::new(store))
    }
}

struct Directory {
    root: PathBuf,
    /// How many files this store has begun to write: no two are written under one name.
    written: AtomicU64,
    /// Shard subdirectories already known to exist on disk, avoiding repeated `stat` calls.
    known_shards: RwLock<HashSet<String>>,
}

impl Directory {
    fn shard_prefix(name: &str) -> &str {
        match name.char_indices().nth(2) {
            Some((idx, _)) => &name[..idx],
            None => name,
        }
    }

    /// Where the file with this name lies.
    fn place(&self, name: &str) -> PathBuf {
        self.root.join(Self::shard_prefix(name)).join(name)
    }

    /// The name a file of this process is written under before it is moved into place.
    fn in_the_making(&self, name: &str) -> String {
        let count = self.written.fetch_add(1, Ordering::Relaxed);
        format!(".{name}.{}-{count}{PART}", std::process::id())
    }

    /// Removes what a process that is gone left half written. What this process is writing
    /// is left alone.
    fn sweep(&self) {
        let ours = format!(".{}-", std::process::id());
        let Ok(shards) = fs::read_dir(&self.root) else {
            return;
        };
        let mut existing = HashSet::new();
        for shard in shards.flatten() {
            let shard_path = shard.path();
            let Ok(files) = fs::read_dir(&shard_path) else {
                continue;
            };
            if let Some(shard_name) = shard.file_name().to_str() {
                existing.insert(shard_name.to_owned());
            }
            for file in files.flatten() {
                let raw_name = file.file_name();
                // Fast skip: normal blob names never start with '.'.
                if !raw_name.as_encoded_bytes().starts_with(b".") {
                    continue;
                }
                let name = raw_name.to_string_lossy();
                if name.ends_with(PART) && !name.contains(&ours) {
                    // Best effort: a leftover that stays is in nobody's way.
                    let _ = fs::remove_file(file.path());
                }
            }
        }
        if !existing.is_empty() {
            self.known_shards
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(existing);
        }
    }

    fn ensure_shard(&self, shard: &str, dir: &Path) -> io::Result<()> {
        if self
            .known_shards
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(shard)
        {
            return Ok(());
        }
        if !dir.is_dir() {
            fs::create_dir_all(dir)?;
            // The directory itself has to be there after a crash, too.
            File::open(&self.root)?.sync_all()?;
        }
        self.known_shards
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(shard.to_owned());
        Ok(())
    }

    fn write(&self, name: &str, bytes: &[u8], place: &Path) -> io::Result<()> {
        let no_parent = || io::Error::new(ErrorKind::InvalidInput, "a file has a directory");
        let dir = place.parent().ok_or_else(no_parent)?;
        self.ensure_shard(Self::shard_prefix(name), dir)?;
        let part = dir.join(self.in_the_making(name));
        let moved = (|| {
            let mut file = File::create(&part)?;
            file.write_all(bytes)?;
            file.sync_data()?;
            fs::rename(&part, place)?;
            File::open(dir)?.sync_all()
        })();
        if moved.is_err() {
            let _ = fs::remove_file(&part);
        }
        moved
    }
}

impl Blobs for Directory {
    fn names_with_prefix(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
        if prefix.len() < 2 || !is_name(prefix) {
            return Err(not_a_name(prefix));
        }
        let dir = self.root.join(&prefix[..2]);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(failed(&dir, &e)),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| failed(&dir, &e))?;
            if let Some(name) = entry.file_name().to_str()
                && name.starts_with(prefix)
                && is_name(name)
            {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    fn remove(&self, name: &str) -> Result<(), StoreError> {
        if !is_name(name) {
            return Err(not_a_name(name));
        }
        let file = self.place(name);
        match fs::remove_file(&file) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(failed(&file, &e)),
        }
    }

    fn put(&self, name: &str, bytes: &[u8]) -> Result<(), StoreError> {
        if !is_name(name) {
            return Err(not_a_name(name));
        }
        let place = self.place(name);
        if place.is_file() {
            return Ok(());
        }
        self.write(name, bytes, &place)
            .map_err(|error| failed(&place, &error))
    }

    fn len(&self, name: &str) -> Result<Option<u64>, StoreError> {
        if !is_name(name) {
            return Ok(None);
        }
        let place = self.place(name);
        match fs::metadata(&place) {
            Ok(found) if found.is_file() => Ok(Some(found.len())),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(failed(&place, &error)),
        }
    }

    fn read(&self, name: &str, offset: u64, most: usize) -> Result<Vec<u8>, StoreError> {
        if !is_name(name) || most == 0 {
            return Ok(Vec::new());
        }
        let place = self.place(name);
        let mut file = match File::open(&place) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(failed(&place, &error)),
        };
        let len = file
            .metadata()
            .map_err(|error| failed(&place, &error))?
            .len();
        if offset >= len {
            return Ok(Vec::new());
        }
        let want = usize::try_from(len.saturating_sub(offset))
            .unwrap_or(most)
            .min(most);
        read_range_from_file(&mut file, offset, want).map_err(|error| failed(&place, &error))
    }
}
pub mod diagnostics;
