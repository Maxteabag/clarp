//! Reusable in-place `VecModel` synchronization helpers for Slint models.
//!
//! Replacing a Slint list property with `ModelRc::new(VecModel::from(items))`
//! tears down every instantiated widget in the corresponding `for` loop,
//! destroys text layouts and caches, and forces a full relayout. These helpers
//! keep the backing `VecModel<T>` alive across refreshes, touching only rows
//! whose contents actually changed and pushing/removing only length deltas.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;

use slint::{Model, ModelRc, VecModel};

/// Returns `true` when two `ModelRc<T>` instances hold equal elements in order.
/// Uses pointer identity as an O(1) fast path before comparing rows.
pub(crate) fn model_rc_eq<T: PartialEq + Clone + 'static>(a: &ModelRc<T>, b: &ModelRc<T>) -> bool {
    if a == b {
        return true;
    }
    a.row_count() == b.row_count() && a.iter().zip(b.iter()).all(|(left, right)| left == right)
}

/// Synchronizes a `VecModel<T>` in place with `next`, updating only indices
/// where `old != new` and pushing or removing only the tail length delta.
/// Returns `true` if any row was modified, inserted, or removed.
pub(crate) fn sync_vec_model<T: PartialEq + Clone + 'static>(
    model: &VecModel<T>,
    next: Vec<T>,
) -> bool {
    sync_vec_model_with(model, next, |_, _| false)
}

/// Like [`sync_vec_model`], but invokes `prepare(old, &mut new)` before the
/// equality comparison on each overlapping index so callers can preserve or
/// sync nested `ModelRc` fields and avoid spurious pointer-inequality redraws.
/// `prepare` returns `true` when it mutated a nested model in place.
pub(crate) fn sync_vec_model_with<T: PartialEq + Clone + 'static>(
    model: &VecModel<T>,
    next: Vec<T>,
    mut prepare: impl FnMut(&T, &mut T) -> bool,
) -> bool {
    let old_len = model.row_count();
    let new_len = next.len();
    let shared = old_len.min(new_len);
    let mut changed = false;
    let mut iter = next.into_iter();

    for (index, mut row) in iter.by_ref().take(shared).enumerate() {
        if let Some(old) = model.row_data(index) {
            if prepare(&old, &mut row) {
                changed = true;
            }
            if old != row {
                model.set_row_data(index, row);
                changed = true;
            }
        }
    }

    if old_len > new_len {
        for _ in new_len..old_len {
            model.remove(model.row_count() - 1);
        }
        changed = true;
    } else if new_len > old_len {
        for row in iter {
            model.push(row);
        }
        changed = true;
    }

    changed
}

/// Synchronizes a Slint property backed by `ModelRc<T>` in place when it
/// already wraps a `VecModel<T>`, or attaches a new `VecModel<T>` once on first
/// population. Avoids allocating a `VecModel` when both current and `next` are
/// empty. Returns `true` if the model changed.
pub(crate) fn sync_model_rc<T: PartialEq + Clone + 'static>(
    current: &ModelRc<T>,
    next: Vec<T>,
    attach: impl FnOnce(ModelRc<T>),
) -> bool {
    sync_model_rc_with(current, next, |_, _| false, attach)
}

/// Like [`sync_model_rc`], running `prepare(old, &mut new)` on each overlapping
/// row to preserve/sync nested `ModelRc` fields in place.
pub(crate) fn sync_model_rc_with<T: PartialEq + Clone + 'static>(
    current: &ModelRc<T>,
    next: Vec<T>,
    prepare: impl FnMut(&T, &mut T) -> bool,
    attach: impl FnOnce(ModelRc<T>),
) -> bool {
    if let Some(vec_model) = current.as_any().downcast_ref::<VecModel<T>>() {
        return sync_vec_model_with(vec_model, next, prepare);
    }
    if next.is_empty() && current.row_count() == 0 {
        return false;
    }
    attach(ModelRc::new(VecModel::from(next)));
    true
}

/// Synchronizes a nested `ModelRc<T>` field on a struct in place, preserving
/// the existing `Rc<VecModel<T>>` identity whenever possible so the enclosing
/// struct's `PartialEq` check remains `true` on unchanged ticks.
pub(crate) fn sync_nested_model_rc<T: PartialEq + Clone + 'static>(
    slot: &mut ModelRc<T>,
    next: Vec<T>,
) -> bool {
    if let Some(vec_model) = slot.as_any().downcast_ref::<VecModel<T>>() {
        return sync_vec_model(vec_model, next);
    }
    if next.is_empty() && slot.row_count() == 0 {
        return false;
    }
    *slot = ModelRc::new(VecModel::from(next));
    true
}

/// Preserves `old`'s `ModelRc<T>` handle inside `new` when their contents are
/// identical, or updates `old`'s backing `VecModel<T>` in place and copies its
/// handle into `new`. Returns `true` if any element changed or the handle
/// could not be reused.
pub(crate) fn reuse_nested_model_rc<T: PartialEq + Clone + 'static>(
    old: &ModelRc<T>,
    new: &mut ModelRc<T>,
) -> bool {
    reuse_nested_model_rc_with(old, new, |_, _| false)
}

/// Like [`reuse_nested_model_rc`], running `prepare(old_item, &mut new_item)`
/// on each overlapping index so deeply nested `ModelRc` fields (e.g.
/// `MessageBlock.rows` / `TableRow.cells`) also preserve their handles in place.
pub(crate) fn reuse_nested_model_rc_with<T: PartialEq + Clone + 'static>(
    old: &ModelRc<T>,
    new: &mut ModelRc<T>,
    prepare: impl FnMut(&T, &mut T) -> bool,
) -> bool {
    if old == new {
        return false;
    }
    if old.row_count() == 0 && new.row_count() == 0 {
        *new = old.clone();
        return false;
    }
    if let Some(vec_model) = old.as_any().downcast_ref::<VecModel<T>>() {
        let items: Vec<T> = new.iter().collect();
        let changed = sync_vec_model_with(vec_model, items, prepare);
        *new = old.clone();
        return changed;
    }
    true
}

/// Empties a `ModelRc<T>` in place without allocating a fresh `VecModel`.
pub(crate) fn clear_model_rc<T: Clone + 'static>(
    current: &ModelRc<T>,
    attach: impl FnOnce(ModelRc<T>),
) {
    if current.row_count() == 0 {
        return;
    }
    if let Some(vec_model) = current.as_any().downcast_ref::<VecModel<T>>() {
        vec_model.set_vec(Vec::new());
    } else {
        attach(ModelRc::default());
    }
}

/// Bounded LRU map for decoded `slint::Image` and rasterized page caches so
/// long-running desktop sessions keep RSS bounded without extra crate deps.
pub(crate) struct LruCache<K, V> {
    entries: HashMap<K, (V, u64)>,
    tick: u64,
    cap: usize,
}

impl<K: Eq + Hash + Clone, V> LruCache<K, V> {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
            cap: cap.max(1),
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    pub(crate) fn get<Q: ?Sized + Eq + Hash>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let tick = self.next_tick();
        self.entries.get_mut(key).map(|(value, used)| {
            *used = tick;
            &*value
        })
    }

    pub(crate) fn get_cloned<Q: ?Sized + Eq + Hash>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        V: Clone,
    {
        self.get(key).cloned()
    }

    pub(crate) fn contains_key<Q: ?Sized + Eq + Hash>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.entries.contains_key(key)
    }

    pub(crate) fn insert(&mut self, key: K, value: V) {
        self.insert_with_evict(key, value, |_| true);
    }

    /// Inserts `(key, value)` and evicts the least-recently-used entry that
    /// satisfies `evictable` whenever the map exceeds `cap`.
    pub(crate) fn insert_with_evict(&mut self, key: K, value: V, evictable: impl Fn(&V) -> bool) {
        let tick = self.next_tick();
        self.entries.insert(key, (value, tick));
        while self.entries.len() > self.cap {
            let victim = self
                .entries
                .iter()
                .filter(|(_, (v, _))| evictable(v))
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| k.clone());
            let Some(victim) = victim else { break };
            self.entries.remove(&victim);
        }
    }

    pub(crate) fn get_or_insert_with(&mut self, key: K, make: impl FnOnce() -> V) -> V
    where
        V: Clone,
    {
        if let Some(found) = self.get_cloned(&key) {
            return found;
        }
        let value = make();
        self.insert(key, value.clone());
        value
    }

    pub(crate) fn remove<Q: ?Sized + Eq + Hash>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.entries.remove(key).map(|(value, _)| value)
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&K, &mut V) -> bool) {
        self.entries.retain(|k, (v, _)| keep(k, v));
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    /// Evicts the least-recently-used evictable entries (never `keep_key`)
    /// until the sum of `weight(value)` across all entries is at most `budget`.
    pub(crate) fn evict_to_budget(
        &mut self,
        budget: usize,
        keep_key: &K,
        weight: impl Fn(&V) -> usize,
        evictable: impl Fn(&V) -> bool,
    ) {
        let mut total: usize = self.entries.values().map(|(v, _)| weight(v)).sum();
        while total > budget {
            let victim = self
                .entries
                .iter()
                .filter(|(k, (v, _))| *k != keep_key && evictable(v))
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| k.clone());
            let Some(victim) = victim else { break };
            if let Some((removed, _)) = self.entries.remove(&victim) {
                total = total.saturating_sub(weight(&removed));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn sync_vec_model_updates_only_changed_rows_and_tail_deltas() {
        let model = Rc::new(VecModel::from(vec![10i32, 20, 30]));
        assert!(!sync_vec_model(&model, vec![10, 20, 30]));
        assert!(sync_vec_model(&model, vec![10, 25, 30, 40]));
        assert_eq!(model.iter().collect::<Vec<_>>(), vec![10, 25, 30, 40]);
        assert!(sync_vec_model(&model, vec![10, 25]));
        assert_eq!(model.iter().collect::<Vec<_>>(), vec![10, 25]);
    }

    #[test]
    fn sync_model_rc_reuses_backing_vec_model_identity() {
        let mut prop = ModelRc::<i32>::default();
        let cur = prop.clone();
        assert!(!sync_model_rc(&cur, Vec::new(), |m| prop = m));
        let cur = prop.clone();
        assert!(sync_model_rc(&cur, vec![1, 2, 3], |m| prop = m));
        let original = prop.clone();
        let mut attached = false;
        let cur = prop.clone();
        assert!(sync_model_rc(&cur, vec![1, 4, 3, 5], |m| {
            attached = true;
            prop = m;
        }));
        assert!(!attached, "existing VecModel should be updated in place");
        assert_eq!(
            prop, original,
            "ModelRc pointer identity must stay unchanged"
        );
        assert_eq!(prop.iter().collect::<Vec<_>>(), vec![1, 4, 3, 5]);
        let cur = prop.clone();
        assert!(!sync_model_rc(&cur, vec![1, 4, 3, 5], |m| prop = m));
    }

    #[test]
    fn reuse_nested_model_rc_preserves_pointer_identity() {
        let old = ModelRc::new(VecModel::from(vec![1i32, 2]));
        let mut same = ModelRc::new(VecModel::from(vec![1i32, 2]));
        assert_ne!(old, same);
        assert!(!reuse_nested_model_rc(&old, &mut same));
        assert_eq!(old, same);

        let mut updated = ModelRc::new(VecModel::from(vec![1i32, 3, 4]));
        assert!(reuse_nested_model_rc(&old, &mut updated));
        assert_eq!(old, updated);
        assert_eq!(old.iter().collect::<Vec<_>>(), vec![1, 3, 4]);
    }

    #[test]
    fn reuse_nested_model_rc_with_preserves_deep_handles_and_tail_updates() {
        let inner0 = ModelRc::new(VecModel::from(vec![10i32, 20]));
        let inner1 = ModelRc::new(VecModel::from(vec![30i32]));
        let outer_old = ModelRc::new(VecModel::from(vec![inner0.clone(), inner1.clone()]));

        // Simulate streaming: block 0 unchanged (fresh wrapper), block 1 gained an item.
        let mut outer_new = ModelRc::new(VecModel::from(vec![
            ModelRc::new(VecModel::from(vec![10i32, 20])),
            ModelRc::new(VecModel::from(vec![30i32, 40])),
        ]));
        let changed = reuse_nested_model_rc_with(&outer_old, &mut outer_new, |o, n| {
            reuse_nested_model_rc(o, n)
        });
        assert!(changed);
        assert_eq!(outer_old, outer_new);
        assert_eq!(outer_old.row_data(0).unwrap(), inner0, "unchanged prefix keeps pointer identity");
        assert_eq!(outer_old.row_data(1).unwrap(), inner1, "updated tail mutates existing VecModel");
        assert_eq!(inner1.iter().collect::<Vec<_>>(), vec![30, 40]);

        // Second pass with identical data reports no change.
        let mut outer_same = ModelRc::new(VecModel::from(vec![
            ModelRc::new(VecModel::from(vec![10i32, 20])),
            ModelRc::new(VecModel::from(vec![30i32, 40])),
        ]));
        let changed_again = reuse_nested_model_rc_with(&outer_old, &mut outer_same, |o, n| {
            reuse_nested_model_rc(o, n)
        });
        assert!(!changed_again);
        assert_eq!(outer_old, outer_same);
    }

    #[test]
    fn clear_model_rc_empties_in_place() {
        let mut prop = ModelRc::new(VecModel::from(vec![7i32, 8]));
        let original = prop.clone();
        let cur = prop.clone();
        clear_model_rc(&cur, |m| prop = m);
        assert_eq!(prop, original);
        assert_eq!(prop.row_count(), 0);
    }

    #[test]
    fn lru_cache_evicts_least_recently_used_entry() {
        let mut cache = LruCache::new(2);
        cache.insert("a", 1);
        cache.insert("b", 2);
        assert_eq!(cache.get(&"a"), Some(&1));
        cache.insert("c", 3);
        assert!(cache.contains_key(&"a"));
        assert!(!cache.contains_key(&"b"));
        assert!(cache.contains_key(&"c"));
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn lru_cache_evict_to_budget_respects_byte_cap_and_keep_key() {
        let mut cache = LruCache::new(10);
        cache.insert("old", (10usize, true));
        cache.insert("pinned", (10usize, false));
        cache.insert("mid", (10usize, true));
        cache.insert("new", (10usize, true));
        cache.evict_to_budget(25, &"new", |v| v.0, |v| v.1);
        assert!(!cache.contains_key(&"old"), "oldest evictable entry dropped");
        assert!(!cache.contains_key(&"mid"), "second oldest evictable entry dropped");
        assert!(cache.contains_key(&"pinned"), "non-evictable entry preserved");
        assert!(cache.contains_key(&"new"), "keep_key preserved");
    }
}
