use super::*;
use ring::{
    aead,
    rand::{SecureRandom, SystemRandom},
};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS connector_key_check(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),probe BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS connector_catalog(
 id TEXT PRIMARY KEY, config TEXT NOT NULL, revision TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS connector_grants(
 who TEXT NOT NULL,id TEXT NOT NULL,secret BLOB NOT NULL,login TEXT NOT NULL,
 tools TEXT NOT NULL DEFAULT '[]',PRIMARY KEY(who,id)
);
CREATE TABLE IF NOT EXISTS connector_pending(
 who TEXT NOT NULL,id TEXT NOT NULL,state TEXT NOT NULL,secret BLOB NOT NULL,
 expires INTEGER NOT NULL,
 PRIMARY KEY(who,id)
);
CREATE TABLE IF NOT EXISTS connector_revocations(
 seq INTEGER PRIMARY KEY AUTOINCREMENT,who TEXT NOT NULL,id TEXT NOT NULL,secret BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS connector_audit(
 seq INTEGER PRIMARY KEY AUTOINCREMENT,at INTEGER NOT NULL,who TEXT NOT NULL,id TEXT NOT NULL,event TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS connector_approvals(
 id TEXT PRIMARY KEY,server_id TEXT NOT NULL,tool_name TEXT NOT NULL,arguments_json TEXT NOT NULL,
 requested_by_user_id TEXT NOT NULL,agent_id TEXT NOT NULL,status TEXT NOT NULL,
 resolved_by_user_id TEXT,resolved_at INTEGER,expires_at INTEGER NOT NULL,created_at INTEGER NOT NULL,
 binding TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS connector_forget AFTER DELETE ON connector_grants BEGIN
 INSERT INTO connector_revocations(who,id,secret) VALUES(OLD.who,OLD.id,OLD.secret);
 DELETE FROM connector_approvals WHERE requested_by_user_id=OLD.who AND server_id=OLD.id;
END;
"#;

pub struct Key(aead::LessSafeKey);
impl Key {
    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let key = aead::UnboundKey::new(&aead::AES_256_GCM, bytes).map_err(|_| Error::Store)?;
        Ok(Self(aead::LessSafeKey::new(key)))
    }

    fn existing(dir: &Path) -> Result<Self> {
        let path = dir.join("connector.key");
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 || meta.len() != 32 {
            return Err(Error::Store);
        }
        Self::from_bytes(&fs::read(path)?)
    }

    pub fn open(dir: Option<&Path>) -> Result<Self> {
        let mut bytes = [0u8; 32];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| Error::Store)?;
        if let Some(dir) = dir {
            let path = dir.join("connector.key");
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
            {
                Ok(mut file) => {
                    file.write_all(&bytes)?;
                    file.sync_all()?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Self::existing(dir)
                }
                Err(_) => return Err(Error::Store),
            }
        }
        Self::from_bytes(&bytes)
    }

    fn verified(dir: &Path, db: &Connection) -> Result<Self> {
        let key = Self::existing(dir)?;
        let probe: Vec<u8> = db.query_row(
            "SELECT probe FROM connector_key_check WHERE singleton=1",
            [],
            |r| r.get(0),
        )?;
        let check: String = key.open_record("store", "", "probe", &probe)?;
        if check != "pod-oauth-v1" {
            return Err(Error::Store);
        }
        Ok(key)
    }

    fn initialize(dir: Option<&Path>, db: &Connection) -> Result<Self> {
        db.execute_batch(SCHEMA)?;
        if db.query_row(
            "SELECT EXISTS(SELECT 1 FROM connector_key_check)
            OR EXISTS(SELECT 1 FROM connector_grants)
            OR EXISTS(SELECT 1 FROM connector_pending)
            OR EXISTS(SELECT 1 FROM connector_revocations)",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            return Self::verified(dir.ok_or(Error::Store)?, db);
        }
        let key = Self::open(dir)?;
        let probe = key.seal("store", "", "probe", &"pod-oauth-v1")?;
        db.execute("INSERT INTO connector_key_check VALUES(1,?)", [probe])?;
        Ok(key)
    }

    pub fn seal(&self, who: &str, id: &str, kind: &str, value: &impl Serialize) -> Result<Vec<u8>> {
        let mut nonce = [0; 12];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| Error::Store)?;
        let mut data = serde_json::to_vec(value)?;
        let aad = aead::Aad::from(serde_json::to_vec(&(who, id, kind))?);
        self.0
            .seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(nonce), aad, &mut data)
            .map_err(|_| Error::Store)?;
        let mut sealed = nonce.to_vec();
        sealed.extend(data);
        Ok(sealed)
    }
    pub fn open_record<T: serde::de::DeserializeOwned>(
        &self,
        who: &str,
        id: &str,
        kind: &str,
        sealed: &[u8],
    ) -> Result<T> {
        let nonce = sealed
            .get(..12)
            .ok_or(Error::Store)?
            .try_into()
            .map_err(|_| Error::Store)?;
        let mut data = sealed[12..].to_vec();
        let aad = aead::Aad::from(serde_json::to_vec(&(who, id, kind))?);
        let json = self
            .0
            .open_in_place(aead::Nonce::assume_unique_for_key(nonce), aad, &mut data)
            .map_err(|_| Error::Store)?;
        serde_json::from_slice(json).map_err(|_| Error::Store)
    }
}

pub fn audit(db: &Connection, who: &str, id: &str, event: &str) -> Result<()> {
    db.execute(
        "INSERT INTO connector_audit(at,who,id,event) VALUES(?1,?2,?3,?4)",
        (now(), who, id, event),
    )?;
    Ok(())
}
pub fn offboard(db: &Connection, who: &str) -> rusqlite::Result<usize> {
    db.execute("DELETE FROM connector_pending WHERE who=?1", [who])?;
    db.execute(
        "DELETE FROM connector_approvals WHERE requested_by_user_id=?1 OR resolved_by_user_id=?1",
        [who],
    )?;
    db.execute("INSERT INTO connector_audit(at,who,id,event) SELECT ?1,who,id,'offboard' FROM connector_grants WHERE who=?2",(now(),who))?;
    db.execute("DELETE FROM connector_grants WHERE who=?1", [who])
}

impl Broker {
    pub fn new(db: Arc<Mutex<Connection>>, dir: Option<&Path>, loopback: bool) -> Result<Self> {
        let key = {
            let locked = db.lock().map_err(|_| Error::Store)?;
            Arc::new(Key::initialize(dir, &locked)?)
        };
        Ok(Self {
            db,
            key,
            net: net::Network(loopback),
            locks: Default::default(),
            drain: Default::default(),
        })
    }
    /// Verify a backup against the destination's separately protected key
    /// before moving any current database out of the way.
    pub fn verify_restore(dir: &Path, source: &Path) -> Result<()> {
        let db = Connection::open_with_flags(source, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Key::verified(dir, &db).map(|_| ())
    }
    pub fn personal(dir: &Path, loopback: bool) -> Result<Self> {
        let db = Connection::open(dir.join("connectors.sqlite"))?;
        Self::new(Arc::new(Mutex::new(db)), Some(dir), loopback)
    }
    pub fn with_test_loopback(&mut self) {
        self.net = net::Network(true);
    }
    pub(crate) fn write<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let mut db = self.db.lock().map_err(|_| Error::Store)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }
    pub(crate) fn authorized<T>(
        &self,
        actor: &impl Access,
        f: impl FnOnce(&Connection, &Identity) -> Result<T>,
    ) -> Result<T> {
        self.write(|db| f(db, &actor.identify(db)?))
    }
    pub(crate) fn grant(
        &self,
        db: &Connection,
        who: &str,
        id: &str,
    ) -> Result<(Grant, String, Vec<u8>)> {
        let (blob, login): (Vec<u8>, String) = db
            .query_row(
                "SELECT secret,login FROM connector_grants WHERE who=? AND id=?",
                (who, id),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(Error::Reconnect)?;
        Ok((self.key.open_record(who, id, "grant", &blob)?, login, blob))
    }
    /// Retry the encrypted outbox after a restart even when nobody logs
    /// in again. The server runtime owns the task and cancels it at shutdown.
    pub async fn retry_revocations(&self) {
        loop {
            let _ = self.write(|db| {
                db.execute("DELETE FROM connector_pending WHERE expires <= ?", [now()])?;
                db.execute(
                    "DELETE FROM connector_approvals WHERE expires_at <= ?",
                    [now() * 1000],
                )?;
                Ok(())
            });
            if self.flush(None).await.is_err() {
                eprintln!("connector revocation outbox unavailable");
            }
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    }

    // Local deletion and insertion in this outbox are one SQLite transaction.
    // A failed external revocation can never re-enable a deleted grant.
    pub async fn flush_for(&self, user: &str) {
        // Never turn an already committed disconnect into a transport
        // failure. Unfinished jobs stay durable for the independent worker.
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(2), self.flush(Some(user))).await;
    }

    async fn flush(&self, user: Option<&str>) -> Result<usize> {
        let _guard = self.drain.lock().await;
        let jobs = self.write(|db| {
            let mut stmt = db.prepare(
                "SELECT seq,who,id,secret FROM connector_revocations
                    WHERE (?1 IS NULL OR who=?1) ORDER BY seq",
            )?;
            let rows = stmt.query_map([user], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let mut left = 0;
        for (seq, who, id, blob) in jobs {
            let Ok(mut grant) = self.key.open_record::<Grant>(&who, &id, "grant", &blob) else {
                eprintln!("connector revocation record could not be decrypted");
                left += 1;
                continue;
            };
            let event = if !grant.can_revoke() {
                "revocation_unavailable"
            } else if matches!(grant.revoke(self.net).await, Ok(true)) {
                "revoked"
            } else {
                let secret = self.key.seal(&who, &id, "grant", &grant)?;
                self.write(|db| {
                    db.execute(
                        "UPDATE connector_revocations SET secret=? WHERE seq=?",
                        (secret, seq),
                    )?;
                    Ok(())
                })?;
                left += 1;
                continue;
            };
            self.write(|db| {
                db.execute("DELETE FROM connector_revocations WHERE seq=?", [seq])?;
                audit(db, &who, &id, event)
            })?;
        }
        Ok(left)
    }
}
