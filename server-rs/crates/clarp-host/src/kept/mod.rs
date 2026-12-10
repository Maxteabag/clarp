//! What the Host keeps, read back: one loader, with a declared policy, for every kind.
//!
//! A record that cannot be read never stops the Host: it is LEFT OUT of what the Host does, and
//! no desk ever sees it; it is counted by its kind, and named in the journal by its kind and
//! key, never by what is in it. The count is shown at the Host's own door (`GET /host/start`,
//! the administrator's) and in one line when the Host starts, so that an installation still
//! finds a changed shape: by a number, not by a Host that does not start. Only the
//! configuration, the listener, a store that does not answer and a core thread that does not
//! start stop a start.
//!
//! The policies. `rows`: a kind whose every record stands alone, and whose keys an owner's
//! action alone writes. A row that cannot be read stays where it is, never written over or
//! deleted by the Host, and hidden from every desk (`FleetHandle::kept`). The one write its key
//! may get is the owner's own (a phone that registers the same token again, a peer added again
//! under its name): that is the repair, said in the journal, and the row is no longer counted.
//! The owner's own deletes (a phone unregistered) are said as deletes. Books: every kind whose
//! records the Host writes by itself. A book's record that cannot be read is MOVED aside whole,
//! in one write, never lost: the copy goes under `<key>.unreadable` (beside a copy that stands,
//! the next free name: a copy is never written over) and the key is let go, so its desk starts
//! without it and what it writes there next is new. A copy is counted at every start while it
//! stands, and a delete of its key takes it along, said as one delete.
//!
//! When a kind is judged is declared on it too. A kind some desk reads whole at the start anyway
//! is judged at the start, before the door opens: a start costs what the live fleet weighs. A
//! kind that grows with a history (a run, an event, an attempt) and is read only later, or by
//! key alone, is judged when it is read, by its desk's own type, and is read nowhere raw: by key
//! through `FleetHandle::kept_book`, whole through `FleetHandle::kept_listed`. One judge does
//! both (`judge`): the walk is it over the kinds judged at the start. The door names the kinds
//! judged when read, and the start's line claims only what it read. Every kind is the one or the
//! other (`kept_registry`'s test holds it).

mod watch;

pub use watch::{LeftOut, Name, Rows, Watched, listed_as, rows, typed};

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use clarp_ports::kv::{KeyValue, StoreError, Write};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::unkept::Log;

/// How a kind's records are read back.
///
/// `Rows`: each record stands alone, and its key is written only from a record the Host read
/// or by an owner's action (a token registered, a peer named, a phone's call): a record that
/// cannot be read is left out, and the owner's next write to its key is its repair. `Book`:
/// a kind with any key the Host writes by itself (a fixed key, a provider's name, a document of
/// a desk): a record that cannot be read is set aside under `<key>.unreadable`, once, before
/// anything else, and the desk starts without it and says so; the Host's next write to that key
/// loses nothing, and is no repair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    Rows,
    Book,
}

/// Whether a kind's keys may be printed whole, or not at all (a secret, such as a push token or
/// an opening's token: never one sign of it, the record is said by its place in the count).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Plain,
    Secret,
}

/// When a kind is judged: at the start, before the door opens (a kind some desk lists at the
/// start anyway), or when it is read (a kind that grows with a history: a start reads none of it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Judged {
    AtStart,
    WhenRead,
}

/// What a read of one record found: nothing, a record of its desk's, or one that is not (or was
/// not, and was moved aside), which was judged (`judge`: a row left out, a book's record moved
/// aside) and counted. A desk that
/// would write over what it cannot see (a counter, a ledger's tail) tells the last from the first.
#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    Absent,
    Read(Vec<u8>),
    Unfit,
}

impl Found {
    /// The record, where it is its desk's.
    pub fn read(self) -> Option<Vec<u8>> {
        match self {
            Self::Read(stored) => Some(stored),
            Self::Absent | Self::Unfit => None,
        }
    }
}

/// One kind the Host keeps, declared once beside its desk: its name, whether it is filed under a
/// shelf of its own (`kept.<name>`) or is one of the fleet's tables, its policy, how its keys may
/// be printed, when it is judged, and whether a record is one of its desk's.
#[derive(Clone, Copy)]
pub struct Kind {
    pub name: &'static str,
    pub shelved: bool,
    pub policy: Policy,
    pub key: Key,
    pub judged: Judged,
    pub fits: fn(&[u8]) -> bool,
    /// For a book read entry by entry: the entries of a record that are not its desk's, by
    /// where they are in it. They are carried through (`Carried`).
    pub entries: Option<Entries>,
}

/// Where a record's entries that are not its desk's are.
pub type Entries = fn(&[u8]) -> Vec<String>;

impl Kind {
    /// A kind filed under a shelf of its own.
    pub const fn book(name: &'static str, key: Key, fits: fn(&[u8]) -> bool) -> Self {
        Self {
            name,
            shelved: true,
            policy: Policy::Book,
            key,
            judged: Judged::AtStart,
            fits,
            entries: None,
        }
    }

    /// A kind of rows filed under a shelf of its own.
    pub const fn rows(name: &'static str, key: Key, fits: fn(&[u8]) -> bool) -> Self {
        Self {
            name,
            shelved: true,
            policy: Policy::Rows,
            key,
            judged: Judged::AtStart,
            fits,
            entries: None,
        }
    }

    /// One of the fleet's own tables.
    pub const fn table(
        name: &'static str,
        policy: Policy,
        key: Key,
        fits: fn(&[u8]) -> bool,
    ) -> Self {
        Self {
            name,
            shelved: false,
            policy,
            key,
            judged: Judged::AtStart,
            fits,
            entries: None,
        }
    }

    /// The same kind, read entry by entry.
    pub const fn by_entries(self, entries: Entries) -> Self {
        Self {
            entries: Some(entries),
            ..self
        }
    }

    /// The same kind, judged when it is read and not at the start: read nowhere raw, only
    /// through `FleetHandle::kept_book` and `FleetHandle::kept_listed`.
    pub const fn when_read(self) -> Self {
        Self {
            judged: Judged::WhenRead,
            ..self
        }
    }

    /// The table the store files it under.
    pub fn table_name(&self) -> String {
        if self.shelved {
            format!("kept.{}", self.name)
        } else {
            self.name.to_string()
        }
    }
}

/// Whether bytes are a record of this type.
pub fn fits<T: DeserializeOwned>(stored: &[u8]) -> bool {
    serde_json::from_slice::<T>(stored).is_ok()
}

/// Whether bytes are JSON at all: for a desk that reads its records as JSON values.
pub fn json(stored: &[u8]) -> bool {
    serde_json::from_slice::<serde::de::IgnoredAny>(stored).is_ok()
}

/// Anything at all: for a kind whose values are never read, only its keys.
pub fn any(_: &[u8]) -> bool {
    true
}

/// Whether bytes are text: for a kind kept as plain words.
pub fn text(stored: &[u8]) -> bool {
    std::str::from_utf8(stored).is_ok()
}

/// The entries of a book's document that are not its desk's, taken out of it as they came, to be
/// put back unchanged with every save: left out of what the desk does, never lost.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Carried {
    /// A document that is one list: its items that do not fit.
    items: Vec<Value>,
    /// Of a document that is an object: by field, the items of a list and the entries of a map
    /// that do not fit.
    lists: BTreeMap<String, Vec<Value>>,
    maps: BTreeMap<String, serde_json::Map<String, Value>>,
}

impl Carried {
    /// Where each entry carried is, for the journal and the count: `[<at>]`, `<field>[<at>]`,
    /// `<field>.<key>`.
    pub fn labels(&self) -> Vec<String> {
        let items = (0..self.items.len()).map(|at| format!("[{at}]"));
        let lists = self
            .lists
            .iter()
            .flat_map(|(field, items)| (0..items.len()).map(move |at| format!("{field}[{at}]")));
        let maps = self
            .maps
            .iter()
            .flat_map(|(field, entries)| entries.keys().map(move |key| format!("{field}.{key}")));
        items.chain(lists).chain(maps).collect()
    }

    /// The entries of a map carried whose key the desk's own document holds again: the desk
    /// wrote that key since, and its write is the entry's repair (`FleetHandle::written_over`).
    pub fn written_over(&self, document: &Value) -> Vec<(String, String)> {
        let Some(fields) = document.as_object() else {
            return Vec::new();
        };
        self.maps
            .iter()
            .flat_map(|(field, entries)| {
                let held = fields.get(field).and_then(Value::as_object);
                entries
                    .keys()
                    .filter(move |key| held.is_some_and(|map| map.contains_key(*key)))
                    .map(move |key| (field.clone(), key.clone()))
            })
            .collect()
    }

    /// A map's entry is carried no more.
    pub fn forget(&mut self, field: &str, key: &str) {
        if let Some(entries) = self.maps.get_mut(field) {
            entries.remove(key);
            if entries.is_empty() {
                self.maps.remove(field);
            }
        }
    }

    /// Puts what was carried back into a document about to be saved, as it came. A list's items
    /// go back at its end: their place among the items its desk wrote is not kept (a book whose
    /// order means something, the schedules' list, gets its unfit ones after its own). A map's
    /// entry whose key the desk wrote since is not put back: that write is its repair.
    pub fn put_back(&self, document: &mut Value) {
        if let Value::Array(items) = document {
            items.extend(self.items.iter().cloned());
            return;
        }
        let Some(fields) = document.as_object_mut() else {
            return;
        };
        for (field, items) in &self.lists {
            match fields.get_mut(field) {
                Some(Value::Array(list)) => list.extend(items.iter().cloned()),
                _ => {
                    fields.insert(field.clone(), Value::Array(items.clone()));
                }
            }
        }
        for (field, entries) in &self.maps {
            let map = fields
                .entry(field.clone())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if let Some(map) = map.as_object_mut() {
                for (key, value) in entries {
                    map.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }
    }
}

/// Takes out of a book's document every entry that is not its desk's: each item of a document
/// that is a list, tried as `I`; each item and entry of the named fields of a document that is an
/// object, tried as the book `B` holding that entry alone.
pub fn carry<B: DeserializeOwned, I: DeserializeOwned>(
    document: &mut Value,
    fields: &[&str],
) -> Carried {
    let mut carried = Carried::default();
    if let Value::Array(items) = document {
        let (fit, unfit): (Vec<Value>, Vec<Value>) = std::mem::take(items)
            .into_iter()
            .partition(|item| serde_json::from_value::<I>(item.clone()).is_ok());
        *items = fit;
        carried.items = unfit;
        return carried;
    }
    let Some(object) = document.as_object_mut() else {
        return carried;
    };
    let alone = |field: &str, entry: Value| {
        let mut book = serde_json::Map::new();
        book.insert(field.to_string(), entry);
        serde_json::from_value::<B>(Value::Object(book)).is_ok()
    };
    for field in fields {
        match object.get_mut(*field) {
            Some(Value::Array(items)) => {
                let (fit, unfit): (Vec<Value>, Vec<Value>) = std::mem::take(items)
                    .into_iter()
                    .partition(|item| alone(field, Value::Array(vec![item.clone()])));
                *items = fit;
                if !unfit.is_empty() {
                    carried.lists.insert((*field).to_string(), unfit);
                }
            }
            Some(Value::Object(entries)) => {
                let keys: Vec<String> = entries.keys().cloned().collect();
                for key in keys {
                    let mut one = serde_json::Map::new();
                    one.insert(key.clone(), entries[&key].clone());
                    if !alone(field, Value::Object(one))
                        && let Some(value) = entries.remove(&key)
                    {
                        let carried_map = carried.maps.entry((*field).to_string()).or_default();
                        carried_map.insert(key, value);
                    }
                }
            }
            _ => {}
        }
    }
    carried
}

/// Whether a book's document is its desk's once the entries that are not are carried out of it.
pub fn fits_carried<B: DeserializeOwned, I: DeserializeOwned>(
    stored: &[u8],
    fields: &[&str],
) -> bool {
    let Ok(mut document) = serde_json::from_slice::<Value>(stored) else {
        return false;
    };
    carry::<B, I>(&mut document, fields);
    serde_json::from_value::<B>(document).is_ok()
}

/// A book's document as it is saved: the book, and what was carried put back as it came.
pub fn saved<B: serde::Serialize>(book: &B, carried: &Carried) -> Vec<u8> {
    let mut document = serde_json::to_value(book).unwrap_or(Value::Null);
    carried.put_back(&mut document);
    serde_json::to_vec(&document).unwrap_or_default()
}

/// What the walk asks of a book read entry by entry: where its entries that do not fit are.
pub fn unfit<B: DeserializeOwned, I: DeserializeOwned>(
    stored: &[u8],
    fields: &[&str],
) -> Vec<String> {
    let Ok(mut document) = serde_json::from_slice::<Value>(stored) else {
        return Vec::new();
    };
    carry::<B, I>(&mut document, fields).labels()
}

/// What a set-aside copy's key ends in, before the number of a second copy beside the first
/// (`<key>.unreadable`, `<key>.unreadable.2`, ...). A desk never sees such a key.
pub const SET_ASIDE: &str = ".unreadable";

/// The register of the copies that stand, of every kind (one entry each, written with the move
/// that made the copy and let go with it): what the start counts, whether the copy's own kind is
/// judged at the start or when read. Its keys hold others' keys: none is ever printed.
pub(crate) const KEPT: &[Kind] = &[Kind::book(PARKED, Key::Secret, any)];

/// The register's own kind (`KEPT`).
const PARKED: &str = "set-aside";

/// The register's table.
fn register() -> String {
    format!("kept.{PARKED}")
}

/// The register's key for a copy: its table and its key.
fn parked_key(table: &str, copy: &str) -> String {
    format!("{table}\u{1f}{copy}")
}

/// The name of the `n`th copy of a key (from 1): a copy is never written over.
pub fn copy_name(key: &str, n: usize) -> String {
    if n <= 1 {
        format!("{key}{SET_ASIDE}")
    } else {
        format!("{key}{SET_ASIDE}.{n}")
    }
}

/// The key a set-aside copy was moved from, where this key is a copy.
pub fn copy_of(key: &str) -> Option<&str> {
    if let Some(base) = key.strip_suffix(SET_ASIDE) {
        return Some(base);
    }
    let (first, number) = key.rsplit_once('.')?;
    let numbered = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
    first.strip_suffix(SET_ASIDE).filter(|_| numbered)
}

/// The copies set aside from a key, in their order: they are made one after another and go
/// together with their key, so the first name that is free ends them.
pub fn copies(store: &dyn KeyValue, table: &str, key: &str) -> Result<Vec<String>, StoreError> {
    let mut found = Vec::new();
    while store
        .get(table, &copy_name(key, found.len() + 1))?
        .is_some()
    {
        found.push(copy_name(key, found.len() + 1));
    }
    Ok(found)
}

/// The kind a table is, where the registry has it.
pub fn kind(table: &str) -> Option<&'static Kind> {
    crate::kept_registry::kinds().find(|kind| kind.table_name() == table)
}

/// What is said of a record: its kind, without the shelf the store files it under.
pub fn kind_of(table: &str) -> &str {
    table.strip_prefix("kept.").unwrap_or(table)
}

/// How a key is named in the journal: in full where its kind declares it plain; a secret (a push
/// token, the token of an opening) and a key of a kind the registry does not know are named by
/// nothing of the key, only by their place among the records of that kind so far.
fn named(table: &str, key: &str, place: usize) -> String {
    if kind(table).is_some_and(|kind| kind.key == Key::Plain) {
        key.to_string()
    } else {
        format!("{place} of this kind so far")
    }
}

/// Where a set-aside copy is, as the journal says it: by its key where the key is plain, and
/// beside the record otherwise (a copy's key holds the record's).
fn aside(table: &str, copy: &str, place: usize) -> String {
    if kind(table).is_some_and(|kind| kind.key == Key::Plain) {
        format!("as {copy}")
    } else {
        format!("beside it, {place} of this kind so far")
    }
}

/// The kinds judged, and counted, when they are read, not at the start.
pub fn judged_when_read() -> Vec<&'static str> {
    crate::kept_registry::kinds()
        .filter(|kind| kind.judged == Judged::WhenRead)
        .map(|kind| kind.name)
        .collect()
}

/// Moves an unfit book record aside or records an unfit row as left out.
fn reject_unfit(
    store: &mut dyn KeyValue,
    kind: &Kind,
    table: &str,
    key: &str,
    stored: Vec<u8>,
    left: &LeftOut,
    log: &Log,
) -> Result<(), StoreError> {
    match kind.policy {
        Policy::Rows => left.left_out(table, key, log),
        Policy::Book => {
            // Moved, not copied: the copy under the first free name beside it and the record's
            // own key let go, in one write. The key is free; what its desk writes next is new.
            let aside = copy_name(key, copies(store, table, key)?.len() + 1);
            let moved = [
                (table.to_string(), aside.clone(), Some(stored)),
                (table.to_string(), key.to_string(), None),
                (register(), parked_key(table, &aside), Some(Vec::new())),
            ];
            store.put_together(&moved)?;
            left.set_aside(table, &aside, log);
        }
    }
    Ok(())
}

/// The one judge: a record against its kind's own type and policy. One that fits is its desk's
/// (a book's entries that do not are counted: its desk carries them through). One that does not
/// is a row left out (hidden from every desk until the owner repairs or deletes it), or a book's
/// record moved aside whole to `<key>.unreadable` (the next free name beside it where a copy
/// stands) in one write, before anything else (a store that refuses it is the answer), counted,
/// and said once. A record of a
/// kind the registry does not have is taken as it is (its test finds none).
fn judge(
    store: &mut dyn KeyValue,
    kind: Option<&Kind>,
    table: &str,
    key: &str,
    stored: Vec<u8>,
    left: &LeftOut,
    log: &Log,
) -> Result<Found, StoreError> {
    let Some(kind) = kind else {
        return Ok(Found::Read(stored));
    };
    if (kind.fits)(&stored) {
        if let Some(entries) = kind.entries {
            for at in entries(&stored) {
                left.left_out(table, &format!("{key}#{at}"), log);
            }
        }
        return Ok(Found::Read(stored));
    }
    reject_unfit(store, kind, table, key, stored, left, log)?;
    Ok(Found::Unfit)
}

/// One record of a table, judged as it is read. A key whose record was moved aside, and nothing
/// written there since, is answered as unfit, not absent: a desk that tells the two apart (a
/// counter, a ledger's tail) does not begin anew over what it kept (the copies that stand are
/// known without a read: counted at the start and as they are made).
pub fn judged(
    store: &mut dyn KeyValue,
    table: &str,
    key: &str,
    left: &LeftOut,
    log: &Log,
) -> Result<Found, StoreError> {
    let Some(stored) = store.get(table, key)? else {
        if left.is_left_out(table, &copy_name(key, 1)) {
            return Ok(Found::Unfit);
        }
        return Ok(Found::Absent);
    };
    judge(store, kind(table), table, key, stored, left, log)
}

/// What a whole table holds, each record judged as it is read: those that fit, and the names the
/// others go by (a left-out agent's names are not another's).
#[derive(Default)]
pub struct Listed {
    pub read: Vec<(String, Vec<u8>)>,
    pub names: Vec<Name>,
}

/// A whole table, each record judged (`judge`); a set-aside copy is no record of its desk's.
pub fn listed(
    store: &mut dyn KeyValue,
    table: &str,
    left: &LeftOut,
    log: &Log,
) -> Result<Listed, StoreError> {
    match kind(table) {
        Some(declared) => listed_as(store, table, declared.fits, left, log),
        // A kind the registry does not have is taken as it is (its test finds none).
        None => listed_as(store, table, any, left, log),
    }
}

/// The kinds judged at the start, each whole, before the door opens: the judge over them, so
/// that what the start reads is counted whole (a kind judged when read is not read here).
pub fn walk(store: &mut dyn KeyValue, left: &LeftOut, log: &Log) -> Result<(), StoreError> {
    walk_except(store, left, log, &[])
}

/// Like [`walk`], skipping tables in `skip` that the caller immediately judges and deserializes
/// in one pass via [`rows`] or [`listed`] before the Host opens its door.
pub fn walk_except(
    store: &mut dyn KeyValue,
    left: &LeftOut,
    log: &Log,
    skip: &[&str],
) -> Result<(), StoreError> {
    // First every copy that stands, of a kind judged when read too: a copy is known by the
    // register, not by its name (a key of the desk's own may end so); an entry whose copy
    // somebody removed is let go.
    for (entry, _) in store.list(&register())? {
        let Some((table, copy)) = entry.split_once('\u{1f}') else {
            continue;
        };
        if store.get(table, copy)?.is_some() {
            left.parked(table, copy);
        } else {
            store.delete(&register(), &entry)?;
        }
    }
    for kind in crate::kept_registry::kinds().filter(|kind| kind.judged == Judged::AtStart) {
        let table = kind.table_name();
        if skip.contains(&table.as_str()) {
            continue;
        }
        listed(store, &table, left, log)?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
