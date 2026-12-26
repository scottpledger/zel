//! `SharedMap`: a copy-on-write `BTreeMap` that is cheap to clone.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// The shared value and the hash of its contents, computed on first use. Configuration keys hold
/// many of these and are hashed several times per analyzed target (node key, toolchain cache,
/// edge records), so each map is walked once, not once per hash. The hash is dropped when the
/// value is made unique for mutation (`DerefMut`), the only way to change it.
struct Inner<T> {
    value: T,
    hash: AtomicU64,
}

impl<T> Inner<T> {
    fn new(value: T) -> Arc<Self> {
        Arc::new(Self {
            value,
            hash: AtomicU64::new(0),
        })
    }
}

impl<T: Clone> Clone for Inner<T> {
    fn clone(&self) -> Self {
        // A clone is about to be mutated (`Arc::make_mut`), so it starts without a hash.
        Self {
            value: self.value.clone(),
            hash: AtomicU64::new(0),
        }
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Inner<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.value.fmt(f)
    }
}

impl<T: std::hash::Hash> Inner<T> {
    fn content_hash(&self) -> u64 {
        let h = self.hash.load(Ordering::Relaxed);
        if h != 0 {
            return h;
        }
        use std::hash::Hasher;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.value.hash(&mut hasher);
        let h = hasher.finish() | 1;
        self.hash.store(h, Ordering::Relaxed);
        h
    }
}

/// A `BTreeMap` behind an `Arc`, so cloning a `Package` (done by the package cache on every
/// lookup) shares the target table instead of deep-copying every target and attribute.
///
/// Reads go through `Deref`; mutation (`DerefMut`) is copy-on-write via `Arc::make_mut`, so it
/// stays cheap while the map is uniquely owned (as it is while a package is being loaded).
#[derive(Debug)]
pub struct SharedMap<K, V>(Arc<Inner<BTreeMap<K, V>>>);

impl<K, V> SharedMap<K, V> {
    /// Whether no other handle shares this value (a pool holding the only copy uses this).
    pub fn is_unique(&self) -> bool {
        Arc::strong_count(&self.0) == 1
    }
}

impl<K, V> Clone for SharedMap<K, V> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<K, V> Default for SharedMap<K, V> {
    fn default() -> Self {
        Self(Inner::new(BTreeMap::new()))
    }
}

impl<K: PartialEq, V: PartialEq> PartialEq for SharedMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0.value == other.0.value
    }
}

impl<K: Eq, V: Eq> Eq for SharedMap<K, V> {}

impl<K, V> std::ops::Deref for SharedMap<K, V> {
    type Target = BTreeMap<K, V>;
    fn deref(&self) -> &BTreeMap<K, V> {
        &self.0.value
    }
}

impl<K: Clone + Ord, V: Clone> std::ops::DerefMut for SharedMap<K, V> {
    fn deref_mut(&mut self) -> &mut BTreeMap<K, V> {
        let inner = Arc::make_mut(&mut self.0);
        *inner.hash.get_mut() = 0;
        &mut inner.value
    }
}

impl<K, V> From<BTreeMap<K, V>> for SharedMap<K, V> {
    fn from(m: BTreeMap<K, V>) -> Self {
        Self(Inner::new(m))
    }
}

impl<K: Ord, V> FromIterator<(K, V)> for SharedMap<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        Self(Inner::new(iter.into_iter().collect()))
    }
}

impl<'a, K, V> IntoIterator for &'a SharedMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = std::collections::btree_map::Iter<'a, K, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.value.iter()
    }
}

impl<K: Clone + Ord, V: Clone> IntoIterator for SharedMap<K, V> {
    type Item = (K, V);
    type IntoIter = std::collections::btree_map::IntoIter<K, V>;
    fn into_iter(self) -> Self::IntoIter {
        Arc::try_unwrap(self.0)
            .map(|inner| inner.value)
            .unwrap_or_else(|a| a.value.clone())
            .into_iter()
    }
}

impl<K: Ord, V: Ord> PartialOrd for SharedMap<K, V> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: Ord, V: Ord> Ord for SharedMap<K, V> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if Arc::ptr_eq(&self.0, &other.0) {
            std::cmp::Ordering::Equal
        } else {
            self.0.value.cmp(&other.0.value)
        }
    }
}

impl<K: std::hash::Hash, V: std::hash::Hash> std::hash::Hash for SharedMap<K, V> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.0.content_hash())
    }
}

/// A copy-on-write `Arc<T>`: cloning shares the value, `DerefMut` clones it only when shared.
///
/// Used for the fields of large, frequently cloned keys (e.g. a build configuration, which every
/// configured target and dependency edge carries) whose contents rarely change.
#[derive(Debug)]
pub struct Shared<T>(Arc<Inner<T>>);

impl<T: Default> Default for Shared<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Shared<T> {
    pub fn new(v: T) -> Self {
        Self(Inner::new(v))
    }

    /// Whether no other handle shares this value (a pool holding the only copy uses this).
    pub fn is_unique(&self) -> bool {
        Arc::strong_count(&self.0) == 1
    }
}

impl<T> std::ops::Deref for Shared<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0.value
    }
}

impl<T: Clone> std::ops::DerefMut for Shared<T> {
    fn deref_mut(&mut self) -> &mut T {
        let inner = Arc::make_mut(&mut self.0);
        *inner.hash.get_mut() = 0;
        &mut inner.value
    }
}

impl<T> From<T> for Shared<T> {
    fn from(v: T) -> Self {
        Self::new(v)
    }
}

impl<T: PartialEq> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0.value == other.0.value
    }
}

impl<T: Eq> Eq for Shared<T> {}

impl<T: PartialOrd> PartialOrd for Shared<T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        if Arc::ptr_eq(&self.0, &other.0) {
            Some(std::cmp::Ordering::Equal)
        } else {
            self.0.value.partial_cmp(&other.0.value)
        }
    }
}

impl<T: Ord> Ord for Shared<T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if Arc::ptr_eq(&self.0, &other.0) {
            std::cmp::Ordering::Equal
        } else {
            self.0.value.cmp(&other.0.value)
        }
    }
}

impl<T: std::hash::Hash> std::hash::Hash for Shared<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.0.content_hash())
    }
}

impl<T, A> FromIterator<A> for Shared<T>
where
    T: FromIterator<A>,
{
    fn from_iter<I: IntoIterator<Item = A>>(iter: I) -> Self {
        Self::new(T::from_iter(iter))
    }
}

/// A pool that hands out one shared copy of each distinct value, so thousands of actions with the
/// same environment hold one allocation between them. Sharded by content hash so parallel analysis
/// workers rarely meet on a lock.
pub struct SharedPool<S> {
    shards: [std::sync::Mutex<std::collections::HashSet<S>>; SharedPool::<()>::SHARDS],
}

impl<S> SharedPool<S> {
    const SHARDS: usize = 16;
}

impl<S> Default for SharedPool<S> {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(
                |_| std::sync::Mutex::new(std::collections::HashSet::new()),
            ),
        }
    }
}

impl<S: PoolEntry> SharedPool<S> {
    /// Drops the pooled values nothing else refers to any more, so a pool does not keep the
    /// environments of discarded analyses alive.
    pub fn purge_unused(&self) {
        for shard in &self.shards {
            shard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|s| !s.is_unique());
        }
    }
}

/// A shared value a [`SharedPool`] can hold.
pub trait PoolEntry: std::hash::Hash + Eq + Clone {
    /// Whether the pool holds the only handle.
    fn is_unique(&self) -> bool;
}

impl<K: Eq + std::hash::Hash, V: Eq + std::hash::Hash> PoolEntry for SharedMap<K, V> {
    fn is_unique(&self) -> bool {
        SharedMap::is_unique(self)
    }
}

impl<T: Eq + std::hash::Hash> PoolEntry for Shared<T> {
    fn is_unique(&self) -> bool {
        Shared::is_unique(self)
    }
}

impl<S: std::hash::Hash + Eq + Clone> SharedPool<S> {
    /// The pooled copy equal to `value`, adding `value` itself when it is the first of its kind.
    pub fn intern(&self, value: S) -> S {
        use std::hash::Hasher;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        value.hash(&mut h);
        let shard = (h.finish() as usize) % Self::SHARDS;
        let mut set = self.shards[shard]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(found) = set.get(&value) {
            return found.clone();
        }
        set.insert(value.clone());
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::{Hash, Hasher};

    fn h<T: Hash>(v: &T) -> u64 {
        let mut s = std::collections::hash_map::DefaultHasher::new();
        v.hash(&mut s);
        s.finish()
    }

    #[test]
    fn a_pool_returns_one_copy_per_distinct_value() {
        let pool: SharedPool<SharedMap<String, String>> = SharedPool::default();
        let a: SharedMap<String, String> =
            [("k".to_string(), "v".to_string())].into_iter().collect();
        let b: SharedMap<String, String> =
            [("k".to_string(), "v".to_string())].into_iter().collect();
        let c: SharedMap<String, String> =
            [("k".to_string(), "w".to_string())].into_iter().collect();
        let (pa, pb, pc) = (pool.intern(a), pool.intern(b), pool.intern(c));
        assert!(Arc::ptr_eq(&pa.0, &pb.0));
        assert!(!Arc::ptr_eq(&pa.0, &pc.0));
        // Only the pool still holds `pc`'s value once the handle is gone.
        drop(pc);
        drop(pa);
        pool.purge_unused();
        let again: SharedMap<String, String> =
            [("k".to_string(), "v".to_string())].into_iter().collect();
        assert!(Arc::ptr_eq(&pb.0, &pool.intern(again).0));
    }

    #[test]
    fn the_cached_hash_follows_every_change_and_agrees_between_equal_maps() {
        let mut a: SharedMap<String, String> = SharedMap::default();
        let empty = h(&a);
        a.insert("k".into(), "v".into());
        let one = h(&a);
        assert_ne!(empty, one);
        // A clone shares the value and its hash; mutating the clone leaves the original alone.
        let mut b = a.clone();
        assert_eq!(h(&b), one);
        b.insert("k".into(), "w".into());
        assert_ne!(h(&b), one);
        assert_eq!(h(&a), one);
        b.insert("k".into(), "v".into());
        assert_eq!(h(&b), one);
        assert_eq!(a, b);
        // Equal maps built separately hash alike.
        let c: SharedMap<String, String> =
            [("k".to_string(), "v".to_string())].into_iter().collect();
        assert_eq!(h(&c), one);
        b.remove("k");
        assert_eq!(h(&b), empty);
    }

    #[test]
    fn shared_values_rehash_after_mutation_too() {
        let mut a: Shared<Vec<String>> = Shared::new(vec!["x".into()]);
        let before = h(&a);
        a.push("y".into());
        assert_ne!(h(&a), before);
        a.pop();
        assert_eq!(h(&a), before);
    }
}
