//! `LeftOut` tracking, typed row decoding, and the `Watched` key-value wrapper.

use super::*;

/// What the Host left out, by the table and key it is under: what the door counts.
#[derive(Default)]
pub struct LeftOut {
    held: Mutex<BTreeMap<String, BTreeSet<String>>>,
    not_run: Mutex<BTreeMap<String, u64>>,
}

impl LeftOut {
    /// Counts a record of a table: its place among that table's so far, where it is new.
    fn add(&self, table: &str, key: &str) -> Option<usize> {
        let mut held = self.held.lock().ok()?;
        let keys = held.entry(table.to_string()).or_default();
        keys.insert(key.to_string()).then_some(keys.len())
    }

    /// Counts a record no more: its place among that table's before, where it was counted.
    fn remove(&self, table: &str, key: &str) -> Option<usize> {
        let mut held = self.held.lock().ok()?;
        let keys = held.get_mut(table)?;
        let place = keys.len();
        let was = keys.remove(key);
        held.retain(|_, keys| !keys.is_empty());
        was.then_some(place)
    }

    /// A record that cannot be read: counted, and said once by its kind and key.
    pub fn left_out(&self, table: &str, key: &str, log: &Log) {
        if let Some(place) = self.add(table, key) {
            log.line(&format!(
                "clarp-host: a record of the kind {} could not be read and is left out: {}",
                kind_of(table),
                named(table, key, place)
            ));
        }
    }

    /// A write to a key that was left out: the owner's own, which repairs it. Answers whether
    /// it was one.
    pub fn written(&self, table: &str, key: &str, log: &Log) -> bool {
        let Some(place) = self.remove(table, key) else {
            return false;
        };
        log.line(&format!(
            "clarp-host: a record of the kind {} that could not be read was written anew: {}",
            kind_of(table),
            named(table, key, place)
        ));
        true
    }

    /// A key that was left out and is now deleted: said as what it is, and no longer counted.
    pub fn deleted(&self, table: &str, key: &str, log: &Log) {
        if let Some(place) = self.remove(table, key) {
            log.line(&format!(
                "clarp-host: a record of the kind {} that could not be read was deleted: {}",
                kind_of(table),
                named(table, key, place)
            ));
        }
    }

    /// A record a desk left out is used after all (a call's binding recovered once its agent
    /// answered): no longer counted, and said.
    pub fn recovered(&self, table: &str, key: &str, log: &Log) {
        if let Some(place) = self.remove(table, key) {
            log.line(&format!(
                "clarp-host: a record of the kind {} that was left out is used after all: {}",
                kind_of(table),
                named(table, key, place)
            ));
        }
    }

    /// A book's record that could not be read, moved aside to `copy`: the copy counted while it
    /// stands, and said once.
    pub fn set_aside(&self, table: &str, copy: &str, log: &Log) {
        if let Some(place) = self.add(table, copy) {
            log.line(&format!(
                "clarp-host: a record of the kind {} could not be read and is set aside {}: its desk starts without it",
                kind_of(table),
                aside(table, copy, place)
            ));
        }
    }

    /// A copy set aside before, still standing: counted at every start, until somebody removes it.
    pub fn parked(&self, table: &str, copy: &str) {
        self.add(table, copy);
    }

    /// A key deleted with the copies set aside beside it: one delete, said as one, and the copies
    /// no longer counted.
    pub fn deleted_with(&self, table: &str, key: &str, copies: &[String], log: &Log) {
        let mut place = self.remove(table, key);
        for copy in copies {
            place = place.or(self.remove(table, copy));
        }
        log.line(&format!(
            "clarp-host: a record of the kind {} was deleted with the {} set aside beside it: {}",
            kind_of(table),
            copies.len(),
            named(table, key, place.unwrap_or(copies.len()))
        ));
    }

    /// A deleted agent whose goals could not be retired: its record was read, and its ledger is
    /// retired at a later start. Counted until then, and said in its own words.
    pub fn retire_later(&self, table: &str, key: &str, log: &Log) {
        if self.add(table, key).is_some() {
            log.line(&format!(
                "clarp-host: a deleted agent's goals could not be retired now and are retired at a later start: {key}"
            ));
        }
    }

    /// An agent the Host keeps and does not run, for want of its tool here: counted by its tool
    /// (`GET /host/start`'s `not_run`), not as left out.
    pub fn not_run(&self, tool: &str) {
        if let Ok(mut not_run) = self.not_run.lock() {
            *not_run.entry(tool.to_string()).or_default() += 1;
        }
    }

    /// How many agents the Host keeps and does not run, by their tool.
    pub fn not_run_counts(&self) -> BTreeMap<String, u64> {
        self.not_run
            .lock()
            .map(|not_run| not_run.clone())
            .unwrap_or_default()
    }

    /// Whether this key is one that was left out.
    pub fn is_left_out(&self, table: &str, key: &str) -> bool {
        self.held
            .lock()
            .is_ok_and(|held| held.get(table).is_some_and(|keys| keys.contains(key)))
    }

    /// How many records of each kind are left out: only kinds that have one.
    pub fn counts(&self) -> BTreeMap<String, u64> {
        let held = self
            .held
            .lock()
            .map(|held| held.clone())
            .unwrap_or_default();
        held.into_iter()
            .filter(|(_, keys)| !keys.is_empty())
            .map(|(table, keys)| {
                let count = u64::try_from(keys.len()).unwrap_or(u64::MAX);
                (kind_of(&table).to_string(), count)
            })
            .collect()
    }

    /// The one line a start says of it.
    pub fn line(&self) -> String {
        let counts = self.counts();
        if counts.is_empty() {
            return "clarp-host: every record read at the start could be read".to_string();
        }
        let total: u64 = counts.values().sum();
        let each: Vec<String> = counts
            .iter()
            .map(|(kind, count)| format!("{kind} {count}"))
            .collect();
        format!(
            "clarp-host: {total} records read at the start could not be read and are left out ({})",
            each.join(", ")
        )
    }
}

/// The name a record that was left out keeps: its session and the name it goes by, where its
/// bytes are JSON that name them. A left-out agent's names are not another's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Name {
    pub agent_id: String,
    pub session: String,
    pub persona: String,
    pub voice_id: String,
}

impl Name {
    /// The names in bytes that are JSON, where they name any.
    pub fn of(stored: &[u8]) -> Option<Self> {
        let value: Value = serde_json::from_slice(stored).ok()?;
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        let name = Self {
            agent_id: text("agent_id").unwrap_or_default(),
            session: text("session").unwrap_or_default(),
            persona: text("persona").unwrap_or_default(),
            voice_id: text("voice_id").unwrap_or_default(),
        };
        (!name.session.is_empty() || !name.persona.is_empty()).then_some(name)
    }
}

/// The rows of a kind its desk could read as its type, and the names of those it could not.
pub struct Rows<T> {
    pub read: Vec<(String, T)>,
    pub names: Vec<Name>,
}

/// A kind of rows judged as its desk's type `T` (the one judge, with `T` for its type): a store
/// that does not answer is an error (it stops a start); a record that is not a `T` is left out,
/// counted and said. Parses each valid record once instead of validating and deserializing again.
pub fn rows<T: DeserializeOwned>(
    store: &mut dyn KeyValue,
    table: &str,
    left: &LeftOut,
    log: &Log,
) -> Result<Rows<T>, StoreError> {
    let declared = kind(table).copied().unwrap_or(UNDECLARED);
    let is_register = table == register();
    let raw = store.list(table)?;
    let mut rows = Rows {
        read: Vec::with_capacity(raw.len()),
        names: Vec::new(),
    };
    for (key, stored) in raw {
        // A copy set aside is no record of its desk's: counted while it stands, and known by
        // the register (read first), not by its name.
        if !is_register && copy_of(&key).is_some() && left.is_left_out(table, &key) {
            continue;
        }
        match serde_json::from_slice::<T>(&stored) {
            Ok(parsed) => {
                if let Some(entries) = declared.entries {
                    for at in entries(&stored) {
                        left.left_out(table, &format!("{key}#{at}"), log);
                    }
                }
                rows.read.push((key, parsed));
            }
            Err(_) => {
                rows.names.extend(Name::of(&stored));
                reject_unfit(store, &declared, table, &key, stored, left, log)?;
            }
        }
    }
    Ok(rows)
}

/// The same judge as `listed`, with the desk's own type as the kind's.
pub fn listed_as(
    store: &mut dyn KeyValue,
    table: &str,
    as_type: fn(&[u8]) -> bool,
    left: &LeftOut,
    log: &Log,
) -> Result<Listed, StoreError> {
    let declared = kind(table).copied().unwrap_or(UNDECLARED);
    let declared = Kind {
        fits: as_type,
        ..declared
    };
    let is_register = table == register();
    let raw = store.list(table)?;
    let mut listed = Listed {
        read: Vec::with_capacity(raw.len()),
        names: Vec::new(),
    };
    for (key, stored) in raw {
        // A copy set aside is no record of its desk's: counted while it stands, and known by
        // the register (read first), not by its name.
        if !is_register && copy_of(&key).is_some() && left.is_left_out(table, &key) {
            continue;
        }
        if (declared.fits)(&stored) {
            if let Some(entries) = declared.entries {
                for at in entries(&stored) {
                    left.left_out(table, &format!("{key}#{at}"), log);
                }
            }
            listed.read.push((key, stored));
        } else {
            listed.names.extend(Name::of(&stored));
            reject_unfit(store, &declared, table, &key, stored, left, log)?;
        }
    }
    Ok(listed)
}

/// What a desk reads as a kind of rows the registry does not have (its test finds none).
const UNDECLARED: Kind = Kind::rows("", Key::Secret, any);

/// Records judged as a `T`, read as one (each fits it).
pub fn typed<T: DeserializeOwned>(listed: Listed) -> Rows<T> {
    let read = listed
        .read
        .into_iter()
        .filter_map(|(key, stored)| Some((key, serde_json::from_slice::<T>(&stored).ok()?)))
        .collect();
    Rows {
        read,
        names: listed.names,
    }
}

/// The store, as the Host writes it: a write to a key that was left out is the owner's repair,
/// and is said; the record is no longer counted.
pub struct Watched {
    inner: Box<dyn KeyValue>,
    left: Arc<LeftOut>,
    log: Log,
}

impl Watched {
    pub fn new(inner: Box<dyn KeyValue>, left: Arc<LeftOut>, log: Log) -> Self {
        Self { inner, left, log }
    }
}

/// The deletes that let a key's copies go, with their entries in the register.
fn gone(table: &str, copies: &[String]) -> Vec<Write> {
    copies
        .iter()
        .flat_map(|copy| {
            [
                (table.to_string(), copy.clone(), None),
                (register(), parked_key(table, copy), None),
            ]
        })
        .collect()
}

impl Watched {
    /// The copies a delete of a book's key takes with it: none where the same write moves a
    /// record of that key aside (a move lets its key go and keeps the copy it makes).
    fn going_with(
        &self,
        table: &str,
        key: &str,
        writes: &[Write],
    ) -> Result<Vec<String>, StoreError> {
        let book = kind(table).is_some_and(|kind| kind.policy == Policy::Book);
        if !book || copy_of(key).is_some() || table == register() {
            return Ok(Vec::new());
        }
        let moved = writes.iter().any(|(written, copy, value)| {
            value.is_some() && written == table && copy_of(copy) == Some(key)
        });
        if moved {
            return Ok(Vec::new());
        }
        // Only what is counted as a copy goes: a key of the desk's own may end so.
        let mut counted = copies(self.inner.as_ref(), table, key)?;
        counted.retain(|copy| self.left.is_left_out(table, copy));
        Ok(counted)
    }
}

impl KeyValue for Watched {
    fn get(&self, table: &str, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get(table, key)
    }

    fn put(&mut self, table: &str, key: &str, value: &[u8]) -> Result<(), StoreError> {
        self.inner.put(table, key, value)?;
        // The Host writes a book's keys by itself: what it writes there repairs nothing (what
        // could not be read was moved aside).
        if kind(table).is_none_or(|kind| kind.policy == Policy::Rows) {
            self.left.written(table, key, &self.log);
        }
        Ok(())
    }

    fn put_together(&mut self, writes: &[Write]) -> Result<(), StoreError> {
        // A key deleted takes the copies set aside beside it, in the same write.
        let mut all = writes.to_vec();
        let mut going = Vec::new();
        for (table, key, value) in writes {
            if value.is_none() {
                let copies = self.going_with(table, key, writes)?;
                all.extend(gone(table, &copies));
                going.push(copies);
            }
        }
        self.inner.put_together(&all)?;
        let mut going = going.into_iter();
        for (table, key, value) in writes {
            if value.is_some() {
                if kind(table).is_none_or(|kind| kind.policy == Policy::Rows) {
                    self.left.written(table, key, &self.log);
                }
                continue;
            }
            match going.next().unwrap_or_default() {
                copies if copies.is_empty() => self.left.deleted(table, key, &self.log),
                copies => self.left.deleted_with(table, key, &copies, &self.log),
            }
        }
        Ok(())
    }

    fn delete(&mut self, table: &str, key: &str) -> Result<bool, StoreError> {
        let copies = self.going_with(table, key, &[])?;
        if copies.is_empty() {
            let was = self.inner.delete(table, key)?;
            self.left.deleted(table, key, &self.log);
            return Ok(was);
        }
        let was = self.inner.get(table, key)?.is_some();
        let mut all = vec![(table.to_string(), key.to_string(), None)];
        all.extend(gone(table, &copies));
        self.inner.put_together(&all)?;
        self.left.deleted_with(table, key, &copies, &self.log);
        Ok(was)
    }

    fn list(&self, table: &str) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        self.inner.list(table)
    }

    fn maintain(&mut self) -> Result<(), StoreError> {
        self.inner.maintain()
    }
}

