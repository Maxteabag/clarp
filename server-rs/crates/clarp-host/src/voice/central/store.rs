//! One private record per Host. A pending disconnect survives a crash or
//! an unavailable Worker and can only be retried, never used for synthesis.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{Error, Result};

const RECORD: &str = "audio-central.json";

#[derive(Serialize, Deserialize)]
pub(super) struct Link {
    pub origin: String,
    pub computer: String,
    pub account: String,
    pub credential: String,
    pub claim_hash: String,
    pub disconnecting: bool,
}

pub(super) fn valid_computer(computer: &str) -> bool {
    (3..=128).contains(&computer.len())
        && computer
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl Link {
    pub fn valid(&self, origin: &str, computer: &str) -> bool {
        let mut parts = self.credential.split('.');
        self.origin == origin
            && self.computer == computer
            && valid_computer(computer)
            && self.account.len() == 36
            && self.account.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_hexdigit(),
            })
            && parts.next() == Some("cav1")
            && parts.next() == Some(self.account.as_str())
            && parts
                .next()
                .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            && parts.next().is_some_and(|s| {
                (32..=256).contains(&s.len())
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
            && parts.next().is_none()
    }
}

pub(super) fn read(dir: &Path) -> Result<Option<Link>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(dir.join(RECORD))
    {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        other => other.map_err(|_| Error::Storage)?,
    };
    let meta = file.metadata().map_err(|_| Error::Storage)?;
    if !meta.is_file()
        || meta.uid() != nix::unistd::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.len() > 8192
    {
        return Err(Error::Storage);
    }
    serde_json::from_reader(file)
        .map(Some)
        .map_err(|_| Error::Storage)
}

pub(super) fn save(dir: &Path, link: Option<&Link>) -> Result<()> {
    let target = dir.join(RECORD);
    let directory = File::open(dir).map_err(|_| Error::Storage)?;
    if let Some(link) = link {
        let temp = dir.join(format!(".audio-central-{}", crate::ids::hex(16)));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)
            .map_err(|_| Error::Storage)?;
        let bytes = serde_json::to_vec(link).map_err(|_| Error::Storage)?;
        let saved = file
            .write_all(&bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::rename(&temp, target));
        if saved.is_err() {
            let _ = fs::remove_file(temp);
            return Err(Error::Storage);
        }
    } else {
        match fs::remove_file(target) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(Error::Storage),
            _ => {}
        }
    }
    directory.sync_all().map_err(|_| Error::Storage)
}
