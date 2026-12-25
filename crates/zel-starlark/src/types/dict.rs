// Copyright 2026 The Bazel Authors. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::types::list::StarlarkError;
use crate::types::mutability::Mutability;
use crate::types::value::Value;
use std::sync::Arc;

/// Callback told about every key looked up with `get`/`in` (`ImmutableKeyTrackingDict`).
#[derive(Clone)]
pub struct KeyObserver(pub Arc<dyn Fn(&Value) + Send + Sync>);

impl std::fmt::Debug for KeyObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyObserver")
    }
}

/// Insertion-ordered dictionary supporting any hashable key.
#[derive(Debug)]
pub struct StarlarkDict {
    pub entries: Vec<(Value, Value)>,
    /// Positions of the string keys by hash, for dicts big enough that scanning `entries` per
    /// lookup is quadratic. Built on first use and rebuilt when `entries` changed behind it.
    index: std::sync::Mutex<Option<StringIndex>>,
    pub frozen: bool,
    pub iter_count: usize,
    pub mutability: Arc<Mutability>,
    /// Tracks looked-up keys (`ctx.var` when required config fragments are reported).
    pub observer: Option<KeyObserver>,
}

/// Entries covered by the index, and the positions of the string keys by hash.
struct StringIndex {
    covered: usize,
    by_hash: std::collections::HashMap<u64, Vec<usize>>,
}

impl std::fmt::Debug for StringIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "StringIndex({})", self.covered)
    }
}

/// Dicts with fewer entries are scanned.
const INDEX_MIN_ENTRIES: usize = 32;

fn string_hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

impl Clone for StarlarkDict {
    fn clone(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            index: std::sync::Mutex::new(None),
            frozen: self.frozen,
            iter_count: self.iter_count,
            mutability: self.mutability.clone(),
            observer: self.observer.clone(),
        }
    }
}

impl PartialEq for StarlarkDict {
    fn eq(&self, other: &Self) -> bool {
        if self.entries.len() != other.entries.len() {
            return false;
        }
        for (k, v) in &self.entries {
            match other
                .entries
                .iter()
                .find(|(k2, _)| k2 == k)
                .map(|(_, v2)| v2)
            {
                Some(v2) if v2 == v => {}
                _ => return false,
            }
        }
        true
    }
}

impl Eq for StarlarkDict {}

impl Default for StarlarkDict {
    fn default() -> Self {
        Self::new()
    }
}

impl StarlarkDict {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            index: std::sync::Mutex::new(None),
            frozen: false,
            iter_count: 0,
            mutability: Mutability::create(),
            observer: None,
        }
    }

    pub fn new_in(mutability: Arc<Mutability>) -> Self {
        Self {
            entries: Vec::new(),
            index: std::sync::Mutex::new(None),
            frozen: false,
            iter_count: 0,
            mutability,
            observer: None,
        }
    }

    pub fn empty_frozen() -> Self {
        Self {
            entries: Vec::new(),
            index: std::sync::Mutex::new(None),
            frozen: true,
            iter_count: 0,
            mutability: Mutability::immutable(),
            observer: None,
        }
    }

    pub fn from_entries(entries: Vec<(Value, Value)>) -> Result<Self, StarlarkError> {
        let mut dict = Self::new();
        for (k, v) in entries {
            if !k.is_hashable() {
                return Err(StarlarkError(format!(
                    "unhashable type: '{}'",
                    k.type_name()
                )));
            }
            dict.insert(k, v)?;
        }
        Ok(dict)
    }

    /// Position of the entry whose key equals `key`.
    fn position(&self, key: &Value) -> Option<usize> {
        let Value::String(wanted) = key else {
            return self.entries.iter().position(|(k, _)| k == key);
        };
        if self.entries.len() < INDEX_MIN_ENTRIES {
            return self.entries.iter().position(|(k, _)| k == key);
        }
        let mut guard = self
            .index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard
            .as_ref()
            .is_none_or(|ix| ix.covered != self.entries.len())
        {
            let mut by_hash: std::collections::HashMap<u64, Vec<usize>> =
                std::collections::HashMap::with_capacity(self.entries.len());
            for (i, (k, _)) in self.entries.iter().enumerate() {
                if let Value::String(s) = k {
                    by_hash.entry(string_hash(s)).or_default().push(i);
                }
            }
            *guard = Some(StringIndex {
                covered: self.entries.len(),
                by_hash,
            });
        }
        let ix = guard.as_ref().expect("index was just built");
        ix.by_hash
            .get(&string_hash(wanted))?
            .iter()
            .copied()
            .find(|&i| matches!(&self.entries[i].0, Value::String(s) if s == wanted))
    }

    /// Appends an entry whose key is not present, keeping the index current.
    fn push_entry(&mut self, key: Value, value: Value) {
        let at = self.entries.len();
        let hash = match &key {
            Value::String(s) => Some(string_hash(s)),
            _ => None,
        };
        self.entries.push((key, value));
        let slot = self
            .index
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ix) = slot {
            if ix.covered == at {
                if let Some(h) = hash {
                    ix.by_hash.entry(h).or_default().push(at);
                }
                ix.covered += 1;
            } else {
                *slot = None;
            }
        }
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen || self.mutability.is_frozen()
    }

    pub fn check_mutable(&self) -> Result<(), StarlarkError> {
        if self.is_frozen() {
            return Err(StarlarkError(
                "trying to mutate a frozen dict value".to_string(),
            ));
        }
        if self.iter_count > 0 {
            return Err(StarlarkError(
                "dict value is temporarily immutable due to active for-loop iteration".to_string(),
            ));
        }
        Ok(())
    }

    pub fn freeze(&mut self) {
        if !self.is_frozen() {
            self.frozen = true;
            for (k, v) in &self.entries {
                k.freeze();
                v.freeze();
            }
        }
    }

    pub fn unsafe_shallow_freeze(&mut self) -> Result<(), StarlarkError> {
        if self.is_frozen() {
            return Err(StarlarkError(
                "cannot call unsafeShallowFreeze() on an object whose Mutability is already frozen"
                    .to_string(),
            ));
        }
        if !self.mutability.allows_unsafe_shallow_freeze() {
            return Err(StarlarkError(
                "cannot call unsafeShallowFreeze() on an object whose Mutability does not allow it"
                    .to_string(),
            ));
        }
        self.mutability = Mutability::immutable();
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, key: &Value) -> Option<&Value> {
        if let Some(o) = &self.observer {
            (o.0)(key);
        }
        self.position(key).map(|i| &self.entries[i].1)
    }

    pub fn get_checked(&self, key: &Value) -> Result<Option<&Value>, StarlarkError> {
        if !key.is_hashable() {
            return Err(StarlarkError(format!(
                "unhashable type: '{}'",
                key.type_name()
            )));
        }
        Ok(self.get(key))
    }

    pub fn contains_key(&self, key: &Value) -> bool {
        if let Some(o) = &self.observer {
            (o.0)(key);
        }
        self.position(key).is_some()
    }

    pub fn contains_key_checked(&self, key: &Value) -> Result<bool, StarlarkError> {
        if !key.is_hashable() {
            return Err(StarlarkError(format!(
                "unhashable type: '{}'",
                key.type_name()
            )));
        }
        Ok(self.contains_key(key))
    }

    pub fn insert(&mut self, key: Value, value: Value) -> Result<Option<Value>, StarlarkError> {
        self.check_mutable()?;
        if !key.is_hashable() {
            return Err(StarlarkError(format!(
                "unhashable type: '{}'",
                key.type_name()
            )));
        }
        if let Some(pos) = self.position(&key) {
            let old = std::mem::replace(&mut self.entries[pos].1, value);
            Ok(Some(old))
        } else {
            self.push_entry(key, value);
            Ok(None)
        }
    }

    pub fn clear(&mut self) -> Result<(), StarlarkError> {
        self.check_mutable()?;
        self.entries.clear();
        *self.index.get_mut().unwrap() = None;
        Ok(())
    }

    pub fn pop(&mut self, key: &Value, default: Option<Value>) -> Result<Value, StarlarkError> {
        if !key.is_hashable() {
            return Err(StarlarkError(format!(
                "unhashable type: '{}'",
                key.type_name()
            )));
        }
        self.check_mutable()?;
        if !key.is_hashable() {
            return Err(StarlarkError(format!(
                "unhashable type: '{}'",
                key.type_name()
            )));
        }
        if let Some(pos) = self.position(key) {
            *self.index.get_mut().unwrap() = None;
            Ok(self.entries.remove(pos).1)
        } else if let Some(def) = default {
            Ok(def)
        } else {
            Err(StarlarkError(format!(
                "key {} not found in dictionary",
                key.repr()
            )))
        }
    }

    pub fn popitem(&mut self) -> Result<(Value, Value), StarlarkError> {
        if self.entries.is_empty() {
            return Err(StarlarkError("popitem: empty dictionary".to_string()));
        }
        self.check_mutable()?;
        *self.index.get_mut().unwrap() = None;
        Ok(self.entries.remove(0))
    }

    pub fn setdefault(&mut self, key: Value, default: Value) -> Result<Value, StarlarkError> {
        self.check_mutable()?;
        if !key.is_hashable() {
            return Err(StarlarkError(format!(
                "unhashable type: '{}'",
                key.type_name()
            )));
        }
        if let Some(pos) = self.position(&key) {
            Ok(self.entries[pos].1.clone())
        } else {
            self.push_entry(key, default.clone());
            Ok(default)
        }
    }

    pub fn update(&mut self, pairs: Vec<(Value, Value)>) -> Result<(), StarlarkError> {
        self.check_mutable()?;
        for (k, v) in pairs {
            self.insert(k, v)?;
        }
        Ok(())
    }

    pub fn keys(&self) -> Vec<Value> {
        self.entries.iter().map(|(k, _)| k.clone()).collect()
    }

    pub fn values(&self) -> Vec<Value> {
        self.entries.iter().map(|(_, v)| v.clone()).collect()
    }

    pub fn items(&self) -> Vec<(Value, Value)> {
        self.entries.clone()
    }

    pub fn union(&self, other: &Self) -> Self {
        self.union_in(other, Mutability::create())
    }

    pub fn union_in(&self, other: &Self, mutability: Arc<Mutability>) -> Self {
        let mut res = Self::new_in(mutability);
        for (k, v) in &self.entries {
            let _ = res.insert(k.clone(), v.clone());
        }
        for (k, v) in &other.entries {
            let _ = res.insert(k.clone(), v.clone());
        }
        res
    }
}

#[cfg(test)]
mod index_tests {
    use super::*;

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    #[test]
    fn indexed_lookups_follow_every_mutation() {
        let mut d = StarlarkDict::new();
        for i in 0..100 {
            d.insert(s(&format!("k{i}")), Value::Bool(i % 2 == 0))
                .unwrap();
        }
        // Mixed key types are found by scanning; strings by the index.
        d.insert(Value::Tuple(vec![s("a")]), Value::None).unwrap();
        assert!(d.contains_key(&s("k57")));
        assert!(!d.contains_key(&s("k100")));
        assert!(d.contains_key(&Value::Tuple(vec![s("a")])));
        // Replacing keeps one entry; appending after the index exists is found.
        assert_eq!(
            d.insert(s("k3"), Value::None).unwrap(),
            Some(Value::Bool(false))
        );
        assert_eq!(d.len(), 101);
        d.insert(s("new"), Value::None).unwrap();
        assert!(d.contains_key(&s("new")));
        // Removal shifts positions; later keys are still found at their new place.
        assert_eq!(d.pop(&s("k10"), None).unwrap(), Value::Bool(true));
        assert!(!d.contains_key(&s("k10")));
        assert_eq!(d.get(&s("k11")), Some(&Value::Bool(false)));
        d.popitem().unwrap();
        assert!(!d.contains_key(&s("k0")));
        assert!(d.contains_key(&s("k1")));
        assert_eq!(
            d.setdefault(s("k1"), Value::None).unwrap(),
            Value::Bool(false)
        );
        d.setdefault(s("fresh"), Value::Bool(true)).unwrap();
        assert_eq!(d.get(&s("fresh")), Some(&Value::Bool(true)));
        // A clone starts with no index and agrees.
        let c = d.clone();
        assert_eq!(c.get(&s("fresh")), Some(&Value::Bool(true)));
        d.clear().unwrap();
        assert!(!d.contains_key(&s("fresh")));
        assert!(d.is_empty());
    }
}
