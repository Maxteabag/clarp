//! The keyboard map (KeyboardMap.qml): bindings per focus state, where a
//! child state inherits its ancestors' bindings and overrides them by
//! action. The shortcut dispatcher and the shortcut bar's hints read the
//! same resolved list.
//!
//! The user's own bindings are kept in settings (`keymap/bindings`) as
//! `{action: {context: {"add": [keys], "remove": [keys]}}}`: keys added to
//! or taken from the defaults in that context and every context under it.
//! A key is a chord ("Ctrl+J") or a double press of one ("Right Right").
//! Typing keys bound further out never reach a text field (the composer,
//! the explorer's search); bound there itself, they do.


mod defaults;
mod editing;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[allow(unused_imports)]
pub use defaults::{Binding, CONTEXTS, Facts, Guard, STATES, context_name};
#[allow(unused_imports)]
pub use editing::{
    Clash, KeyInput, NamedKey, Refusal, add, clashes, customised, display, export, from_settings,
    import, normalize_chord, parse_key, remove, reset, take_over, to_settings,
};

use defaults::{TYPING, parent, state};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Change {
    pub add: Vec<String>,
    pub remove: Vec<String>,
}

/// action → context → change.
pub type Overrides = BTreeMap<String, BTreeMap<String, Change>>;

fn chain(state_name: &str) -> Vec<&'static str> {
    let mut chain = Vec::new();
    let mut current = STATES.iter().copied().find(|s| *s == state_name);
    while let Some(name) = current {
        chain.push(name);
        current = parent(name);
    }
    chain
}

/// The first definition of `action`, for its label and guard.
fn definition(action: &str) -> Option<Binding> {
    STATES.iter().flat_map(|name| state(name)).find(|b| b.action == action)
}

/// Every action a user may bind, with its label: not the keys a control
/// handles itself (the composer's Return) nor the link hints' and cards'
/// digits.
pub fn actions() -> Vec<(&'static str, String)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for name in STATES {
        for entry in state(name) {
            let own = entry.native || entry.action.starts_with("hint-") || entry.action == "artifact-choose" || entry.action == "profile-section";
            if seen.insert(entry.action) && !own {
                out.push((entry.action, entry.label));
            }
        }
    }
    out
}

fn bindable(action: &str) -> bool {
    actions().iter().any(|(a, _)| *a == action)
}

fn is_typing(key: &str) -> bool {
    let first = key.split(' ').next().unwrap_or(key);
    let modified = first.starts_with("Ctrl+") || first.contains("Alt+");
    let base = first.rsplit_once('+').map_or(first, |(_, b)| if b.is_empty() { "+" } else { b });
    !modified && base != "Escape" && !(base.len() > 1 && base.starts_with('F'))
}

/// `defaults` with the user's changes along `chain`, outermost first; the
/// user's own keys lead.
fn with_changes(chain: &[&str], action: &str, defaults: Vec<String>, overrides: &Overrides) -> Vec<String> {
    let Some(contexts) = overrides.get(action) else { return defaults };
    let typing_here = chain.first().is_some_and(|s| TYPING.contains(s));
    let (mut keys, mut added) = (defaults, Vec::<String>::new());
    for (depth, context) in chain.iter().enumerate().rev() {
        let Some(change) = contexts.get(*context) else { continue };
        keys.retain(|k| !change.remove.contains(k));
        added.retain(|k| !change.remove.contains(k));
        for key in &change.add {
            if typing_here && depth > 0 && is_typing(key) {
                continue;
            }
            if !added.contains(key) {
                added.push(key.clone());
            }
        }
    }
    keys.retain(|k| !added.contains(k));
    added.extend(keys);
    added
}

/// Whether the user added `key` to `action` in a context on `chain`.
fn user_added(chain: &[&str], overrides: &Overrides, action: &str, key: &str) -> bool {
    overrides.get(action).is_some_and(|contexts| chain.iter().any(|c| contexts.get(*c).is_some_and(|ch| ch.add.iter().any(|k| k == key))))
}

/// A key the user gave one action is no other action's default there: a
/// default that came later (Ctrl+I for the profile) never takes a key the
/// user already uses.
fn yield_to_user(chain: &[&str], overrides: &Overrides, bindings: &mut [Binding]) {
    if overrides.is_empty() {
        return;
    }
    let taken: HashSet<String> = bindings.iter().flat_map(|b| b.keys.iter().filter(|k| user_added(chain, overrides, b.action, k)).cloned().collect::<Vec<_>>()).collect();
    if taken.is_empty() {
        return;
    }
    for binding in bindings.iter_mut() {
        let action = binding.action;
        binding.keys.retain(|k| !taken.contains(k) || user_added(chain, overrides, action, k));
    }
}

/// Whether one of `action`'s default keys went to another action the user
/// bound it to (`yield_to_user`).
pub fn yields(action: &str, overrides: &Overrides) -> bool {
    let defaults: Vec<String> = STATES.iter().flat_map(|name| state(name)).filter(|b| b.action == action).flat_map(|b| b.keys).collect();
    overrides.iter().any(|(other, contexts)| other != action && contexts.values().any(|ch| ch.add.iter().any(|k| defaults.contains(k))))
}

/// Bindings in effect in `state`, nearest state first; `facts` None ignores
/// the guards (for conflict checks). With facts (what runs and what the bar
/// shows), the user's own keys win over other actions' defaults.
pub fn resolve(state_name: &str, overrides: &Overrides, facts: Option<Facts>) -> Vec<Binding> {
    resolve_with(state_name, overrides, facts, facts.is_some())
}

fn resolve_with(state_name: &str, overrides: &Overrides, facts: Option<Facts>, yielding: bool) -> Vec<Binding> {
    let chain = chain(state_name);
    let (mut result, mut seen) = (Vec::new(), HashSet::new());
    for name in &chain {
        for mut entry in state(name) {
            if !seen.insert(entry.action) {
                continue;
            }
            entry.keys = with_changes(&chain, entry.action, std::mem::take(&mut entry.keys), overrides);
            result.push(entry);
        }
    }
    // Actions the user bound here that this state's map does not have.
    for (action, contexts) in overrides {
        if seen.contains(action.as_str()) || !chain.iter().any(|c| contexts.get(*c).is_some_and(|ch| !ch.add.is_empty())) {
            continue;
        }
        let Some(mut entry) = definition(action).filter(|d| bindable(d.action)) else { continue };
        entry.keys = with_changes(&chain, entry.action, Vec::new(), overrides);
        entry.hint = false;
        result.push(entry);
    }
    if yielding {
        yield_to_user(&chain, overrides, &mut result);
    }
    result.retain(|entry| !entry.keys.is_empty() && facts.is_none_or(|facts| facts.allows(entry.guard)));
    result
}

/// Cached language-independent binding metadata for fast zero-allocation
/// lookup in `action_for` and `double_action` when no user overrides apply.
struct DefaultEntry {
    action: &'static str,
    keys: Vec<String>,
    guard: Guard,
    native: bool,
    depth: usize,
}

fn default_resolved(state_name: &str) -> Option<&'static [DefaultEntry]> {
    static CACHE: OnceLock<HashMap<&'static str, Vec<DefaultEntry>>> = OnceLock::new();
    let table = CACHE.get_or_init(|| {
        let mut map = HashMap::with_capacity(STATES.len());
        for &name in STATES {
            let ch = chain(name);
            let mut seen = HashSet::new();
            let mut entries = Vec::new();
            for (depth, &ctx) in ch.iter().enumerate() {
                for b in state(ctx) {
                    if !seen.insert(b.action) {
                        continue;
                    }
                    if b.keys.is_empty() {
                        continue;
                    }
                    entries.push(DefaultEntry {
                        action: b.action,
                        keys: b.keys,
                        guard: b.guard,
                        native: b.native,
                        depth,
                    });
                }
            }
            map.insert(name, entries);
        }
        map
    });
    table.get(state_name).map(Vec::as_slice)
}

#[inline]
fn is_double_of(key: &str, chord: &str) -> bool {
    key.len() == chord.len() * 2 + 1
        && key.as_bytes().get(chord.len()) == Some(&b' ')
        && key.starts_with(chord)
        && key.ends_with(chord)
}

/// The action `chord` runs in `state`, if any. `native` bindings are left to
/// the focused control.
pub fn action_for(state_name: &str, chord: &str, overrides: &Overrides, facts: Facts) -> Option<&'static str> {
    if overrides.is_empty() {
        let entries = default_resolved(state_name)?;
        return entries
            .iter()
            .find(|entry| facts.allows(entry.guard) && entry.keys.iter().any(|key| key == chord))
            .and_then(|entry| (!entry.native).then_some(entry.action));
    }
    resolve(state_name, overrides, Some(facts))
        .into_iter()
        .find(|entry| entry.keys.iter().any(|key| key == chord))
        .and_then(|entry| (!entry.native).then_some(entry.action))
}

/// How near `state` the binding of `key` to `action` is: 0 is the state
/// itself.
fn depth(chain: &[&str], action: &str, key: &str, overrides: &Overrides) -> usize {
    let added = chain.iter().position(|c| overrides.get(action).and_then(|a| a.get(*c)).is_some_and(|ch| ch.add.iter().any(|k| k == key)));
    let default = chain.iter().position(|c| state(c).iter().any(|b| b.action == action)).filter(|i| state(chain[*i]).iter().any(|b| b.action == action && b.keys.iter().any(|k| k == key)));
    added.into_iter().chain(default).min().unwrap_or(usize::MAX)
}

/// What the second press of `chord` in a row runs in `state`. The first
/// press has already done its own thing, at once, so a double press never
/// delays a key. Where that single press means something bound nearer
/// than the double (Right seeks a clip, unfolds a chat), each press keeps
/// that meaning: pressing it twice is doing it twice.
pub fn double_action(state_name: &str, chord: &str, overrides: &Overrides, facts: Facts) -> Option<&'static str> {
    if overrides.is_empty() {
        let entries = default_resolved(state_name)?;
        let entry = entries
            .iter()
            .find(|e| !e.native && facts.allows(e.guard) && e.keys.iter().any(|k| is_double_of(k, chord)))?;
        if let Some(single) = entries
            .iter()
            .find(|e| facts.allows(e.guard) && e.keys.iter().any(|k| k == chord))
            && single.depth < entry.depth
        {
            return None;
        }
        return Some(entry.action);
    }
    let double = format!("{chord} {chord}");
    let resolved = resolve(state_name, overrides, Some(facts));
    let entry = resolved.iter().find(|e| !e.native && e.keys.contains(&double))?;
    let chain = chain(state_name);
    if let Some(single) = resolved.iter().find(|e| e.keys.iter().any(|k| k == chord))
        && depth(&chain, single.action, chord, overrides) < depth(&chain, entry.action, &double, overrides)
    {
        return None;
    }
    Some(entry.action)
}

/// The keys `action` has in `state`, the user's first, whatever the guards.
pub fn keys_in(state_name: &str, action: &str, overrides: &Overrides) -> Vec<String> {
    resolve(state_name, overrides, None).into_iter().find(|b| b.action == action).map(|b| b.keys).unwrap_or_default()
}

/// The key to show for `action` in `state` (the user's first), spelled
/// for people.
pub fn shown(state_name: &str, action: &str, overrides: &Overrides) -> Option<String> {
    resolve_with(state_name, overrides, None, true).into_iter().find(|b| b.action == action).and_then(|b| b.keys.first().map(|k| display(k)))
}

/// `shown`, or `default` for an action the user never changed: what the
/// cards and their hints spell on every rebuild, without resolving the map.
pub fn shown_or(state_name: &str, action: &str, overrides: &Overrides, default: &str) -> String {
    if overrides.contains_key(action) || yields(action, overrides) { shown(state_name, action, overrides).unwrap_or_default() } else { default.to_owned() }
}

/// Whether the user bound `chord` themselves in `state` (or further out,
/// reaching it): their keys win over vim mode's.
pub fn user_bound(state_name: &str, chord: &str, overrides: &Overrides) -> bool {
    let chain = chain(state_name);
    resolve(state_name, overrides, None).iter().filter(|b| b.keys.iter().any(|k| k == chord)).any(|b| {
        overrides.get(b.action).is_some_and(|contexts| chain.iter().any(|c| contexts.get(*c).is_some_and(|ch| ch.add.iter().any(|k| k == chord))))
    })
}

/// The keys the user bound to `action` themselves that reach `state`,
/// double presses too.
pub fn user_keys(state_name: &str, action: &str, overrides: &Overrides) -> Vec<String> {
    let chain = chain(state_name);
    let Some(contexts) = overrides.get(action) else { return Vec::new() };
    keys_in(state_name, action, overrides).into_iter().filter(|k| chain.iter().any(|c| contexts.get(*c).is_some_and(|ch| ch.add.contains(k)))).collect()
}

/// The shortcut bar's hints for `state`.
pub fn hints(state_name: &str, overrides: &Overrides, facts: Facts) -> Vec<Binding> {
    resolve(state_name, overrides, Some(facts)).into_iter().filter(|entry| entry.hint && facts.allows(entry.hint_guard)).collect()
}

/// Remembers the last key, to tell a double press: the second press of the
/// same key within the window. A key held down repeating is not one.
#[derive(Debug, Default)]
pub struct Presses {
    last: Option<(String, Instant)>,
}

impl Presses {
    /// Notes a press; true when it is the second of a double press.
    pub fn press(&mut self, chord: &str, now: Instant, window: Duration, repeat: bool) -> bool {
        if repeat {
            self.last = None;
            return false;
        }
        let second = self.last.as_ref().is_some_and(|(key, at)| key == chord && now.saturating_duration_since(*at) <= window);
        self.last = if second { None } else { Some((chord.to_owned(), now)) };
        second
    }
}

/// The double press window, in milliseconds, from the setting.
pub fn double_press_window(setting: Option<i64>) -> Duration {
    Duration::from_millis(setting.unwrap_or(300).clamp(150, 1000) as u64)
}

