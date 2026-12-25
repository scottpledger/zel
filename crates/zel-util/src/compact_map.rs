//! `CompactMap`: a small, copy-on-write, string-keyed map for provider and struct fields.
//!
//! Provider instances have a handful of fields, and a `BTreeMap` node always reserves room for
//! eleven entries (about 1 KB for `Value`-sized entries) plus a heap `String` per key. Bazel stores
//! a provider instance as an array of values laid out by a schema shared by all instances
//! (`StarlarkInfoWithSchema`). This map does the same: the sorted key list is an interned
//! `Arc<[FieldKey]>` shared by every instance with the same field names, and the instance owns only
//! its values. Iteration is in key order, as it was for `BTreeMap<String, _>`, and cloning shares
//! everything until a mutation.

use crate::field_key::FieldKey;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

type Keys = Arc<[FieldKey]>;

fn global() -> &'static Mutex<HashSet<Keys>> {
    static T: std::sync::OnceLock<Mutex<HashSet<Keys>>> = std::sync::OnceLock::new();
    T.get_or_init(|| Mutex::new(HashSet::new()))
}

thread_local! {
    static LOCAL: RefCell<HashSet<Keys>> = RefCell::new(HashSet::new());
}

/// The shared copy of a sorted key list.
fn intern_keys(keys: &[FieldKey]) -> Keys {
    LOCAL.with(|local| {
        if let Some(found) = local.borrow().get(keys) {
            return found.clone();
        }
        let shared = {
            let mut all = global()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match all.get(keys) {
                Some(found) => found.clone(),
                None => {
                    let k: Keys = Arc::from(keys);
                    all.insert(k.clone());
                    k
                }
            }
        };
        local.borrow_mut().insert(shared.clone());
        shared
    })
}

#[derive(Debug)]
struct Inner<V> {
    keys: Keys,
    values: Vec<V>,
}

impl<V: Clone> Clone for Inner<V> {
    fn clone(&self) -> Self {
        Self {
            keys: self.keys.clone(),
            values: self.values.clone(),
        }
    }
}

#[derive(Debug)]
pub struct CompactMap<V>(Arc<Inner<V>>);

impl<V> Clone for CompactMap<V> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<V> Default for CompactMap<V> {
    fn default() -> Self {
        Self(Arc::new(Inner {
            keys: intern_keys(&[]),
            values: Vec::new(),
        }))
    }
}

impl<V> CompactMap<V> {
    pub fn len(&self) -> usize {
        self.0.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.values.is_empty()
    }

    fn position(&self, key: &str) -> Result<usize, usize> {
        self.0.keys.binary_search_by(|k| k.as_str().cmp(key))
    }

    pub fn get(&self, key: &str) -> Option<&V> {
        self.position(key).ok().map(|i| &self.0.values[i])
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.position(key).is_ok()
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&FieldKey, &V)> + DoubleEndedIterator {
        self.0.keys.iter().zip(self.0.values.iter())
    }

    pub fn keys(&self) -> impl ExactSizeIterator<Item = &FieldKey> + DoubleEndedIterator {
        self.0.keys.iter()
    }

    pub fn values(&self) -> impl ExactSizeIterator<Item = &V> + DoubleEndedIterator {
        self.0.values.iter()
    }

    /// Builds a map from entries already sorted by key without duplicates.
    fn from_sorted(entries: Vec<(FieldKey, V)>) -> Self {
        let (keys, values): (Vec<FieldKey>, Vec<V>) = entries.into_iter().unzip();
        Self(Arc::new(Inner {
            keys: intern_keys(&keys),
            values,
        }))
    }
}

impl<V: Clone> CompactMap<V> {
    pub fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        let i = self.position(key).ok()?;
        Some(&mut Arc::make_mut(&mut self.0).values[i])
    }

    pub fn insert(&mut self, key: impl Into<FieldKey>, value: V) -> Option<V> {
        let key: FieldKey = key.into();
        match self.position(key.as_str()) {
            Ok(i) => Some(std::mem::replace(
                &mut Arc::make_mut(&mut self.0).values[i],
                value,
            )),
            Err(i) => {
                let inner = Arc::make_mut(&mut self.0);
                let mut keys: Vec<FieldKey> = inner.keys.to_vec();
                keys.insert(i, key);
                inner.keys = intern_keys(&keys);
                inner.values.insert(i, value);
                None
            }
        }
    }

    pub fn remove(&mut self, key: &str) -> Option<V> {
        let i = self.position(key).ok()?;
        let inner = Arc::make_mut(&mut self.0);
        let mut keys: Vec<FieldKey> = inner.keys.to_vec();
        keys.remove(i);
        inner.keys = intern_keys(&keys);
        Some(inner.values.remove(i))
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&FieldKey, &mut V)> {
        let inner = Arc::make_mut(&mut self.0);
        inner.keys.iter().zip(inner.values.iter_mut())
    }
}

impl<V: PartialEq> PartialEq for CompactMap<V> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
            || (self.0.keys == other.0.keys && self.0.values == other.0.values)
    }
}

impl<V: Eq> Eq for CompactMap<V> {}

impl<V: std::hash::Hash> std::hash::Hash for CompactMap<V> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.keys.hash(state);
        self.0.values.hash(state);
    }
}

impl<V: PartialOrd> PartialOrd for CompactMap<V> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        self.iter().partial_cmp(other.iter())
    }
}

impl<V: Ord> Ord for CompactMap<V> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.iter().cmp(other.iter())
    }
}

impl<'a, V> IntoIterator for &'a CompactMap<V> {
    type Item = (&'a FieldKey, &'a V);
    type IntoIter = std::iter::Zip<std::slice::Iter<'a, FieldKey>, std::slice::Iter<'a, V>>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.keys.iter().zip(self.0.values.iter())
    }
}

impl<V: Clone> IntoIterator for CompactMap<V> {
    type Item = (FieldKey, V);
    type IntoIter = std::vec::IntoIter<(FieldKey, V)>;
    fn into_iter(self) -> Self::IntoIter {
        let entries: Vec<(FieldKey, V)> = match Arc::try_unwrap(self.0) {
            Ok(inner) => inner.keys.iter().cloned().zip(inner.values).collect(),
            Err(shared) => shared
                .keys
                .iter()
                .cloned()
                .zip(shared.values.iter().cloned())
                .collect(),
        };
        entries.into_iter()
    }
}

impl<V> FromIterator<(FieldKey, V)> for CompactMap<V> {
    fn from_iter<I: IntoIterator<Item = (FieldKey, V)>>(iter: I) -> Self {
        // A later duplicate replaces an earlier one, as in `BTreeMap`.
        let mut sorted: BTreeMap<FieldKey, V> = BTreeMap::new();
        for (k, v) in iter {
            sorted.insert(k, v);
        }
        Self::from_sorted(sorted.into_iter().collect())
    }
}

impl<V> FromIterator<(String, V)> for CompactMap<V> {
    fn from_iter<I: IntoIterator<Item = (String, V)>>(iter: I) -> Self {
        iter.into_iter()
            .map(|(k, v)| (FieldKey::from(k), v))
            .collect()
    }
}

impl<V> From<BTreeMap<String, V>> for CompactMap<V> {
    fn from(m: BTreeMap<String, V>) -> Self {
        // `BTreeMap<String, _>` is already sorted and unique.
        Self::from_sorted(m.into_iter().map(|(k, v)| (FieldKey::from(k), v)).collect())
    }
}

impl<V: Clone> Extend<(String, V)> for CompactMap<V> {
    fn extend<I: IntoIterator<Item = (String, V)>>(&mut self, iter: I) {
        for (k, v) in iter {
            self.insert(k, v);
        }
    }
}

/// Lookup by field name, shared by the map types that hold provider and struct fields.
pub trait FieldLookup<V> {
    fn field(&self, name: &str) -> Option<&V>;
}

impl<V> FieldLookup<V> for BTreeMap<String, V> {
    fn field(&self, name: &str) -> Option<&V> {
        self.get(name)
    }
}

impl<V> FieldLookup<V> for CompactMap<V> {
    fn field(&self, name: &str) -> Option<&V> {
        self.get(name)
    }
}

impl<V> std::ops::Index<&str> for CompactMap<V> {
    type Output = V;
    fn index(&self, key: &str) -> &V {
        self.get(key).expect("no entry found for key")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn behaves_like_a_sorted_map_and_shares_key_lists() {
        let a: CompactMap<i32> =
            BTreeMap::from([("b".to_string(), 2), ("a".to_string(), 1)]).into();
        let b: CompactMap<i32> = [("a".to_string(), 10), ("b".to_string(), 20)]
            .into_iter()
            .collect();
        assert!(Arc::ptr_eq(&a.0.keys, &b.0.keys));
        assert_eq!(a.get("a"), Some(&1));
        assert_eq!(
            a.keys().map(FieldKey::as_str).collect::<Vec<_>>(),
            ["a", "b"]
        );
        let mut c = a.clone();
        assert_eq!(c.insert("aa", 5), None);
        assert_eq!(c.insert("a", 7), Some(1));
        assert_eq!(
            c.iter().map(|(k, v)| (k.as_str(), *v)).collect::<Vec<_>>(),
            [("a", 7), ("aa", 5), ("b", 2)]
        );
        assert_eq!(a.len(), 2, "the original is untouched");
        assert_eq!(c.remove("aa"), Some(5));
        assert!(Arc::ptr_eq(&c.0.keys, &a.0.keys));
        assert_ne!(a, c);
    }
}
