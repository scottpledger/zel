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
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::{Arc, OnceLock};

/// Callback told about every key looked up with `get`/`in` (`ImmutableKeyTrackingDict`).
#[derive(Clone)]
pub struct KeyObserver(pub Arc<dyn Fn(&Value) + Send + Sync>);

impl std::fmt::Debug for KeyObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyObserver")
    }
}

/// Dicts at least this long get a hash index for `string` keys; shorter ones are scanned.
const INDEX_MIN_LEN: usize = 8;
const NO_NEXT: u32 = u32::MAX;

/// FNV-1a: strings are short and the index never leaves the process.
#[derive(Default)]
struct Fnv(u64);

impl Hasher for Fnv {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        let mut h = if self.0 == 0 {
            0xcbf2_9ce4_8422_2325
        } else {
            self.0
        };
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        self.0 = h;
    }
}

/// Positions of the entries whose key is a string, found by the hash of the key: `heads` holds
/// the first position of each hash and `next` chains the later entries with the same hash
/// (indexed by entry position). Built on the first lookup in a long dict and kept up to date by
/// appends; any other change drops it. A string equals only a string, so a lookup of a string key
/// needs nothing else; other keys scan the entries.
#[derive(Debug, Clone)]
struct StrIndex {
    heads: HashMap<u64, u32, BuildHasherDefault<Fnv>>,
    next: Vec<u32>,
}

fn str_hash(s: &str) -> u64 {
    let mut h = Fnv::default();
    h.write(s.as_bytes());
    h.finish()
}

impl StrIndex {
    fn build(entries: &[(Value, Value)]) -> Self {
        let mut idx = Self {
            heads: HashMap::with_capacity_and_hasher(entries.len(), BuildHasherDefault::default()),
            next: Vec::with_capacity(entries.len()),
        };
        for (pos, (k, _)) in entries.iter().enumerate() {
            idx.push(pos, k);
        }
        idx
    }

    /// Records the entry that was just appended at `pos`.
    fn push(&mut self, pos: usize, key: &Value) {
        let mut next = NO_NEXT;
        if let Value::String(s) = key {
            let h = str_hash(s);
            // Keep the chain in position order: the new entry goes last.
            match self.heads.get(&h) {
                None => {
                    self.heads.insert(h, pos as u32);
                }
                Some(&first) => {
                    let mut cur = first as usize;
                    while self.next[cur] != NO_NEXT {
                        cur = self.next[cur] as usize;
                    }
                    self.next[cur] = pos as u32;
                }
            }
            next = NO_NEXT;
        }
        self.next.push(next);
    }

    fn find(&self, entries: &[(Value, Value)], key: &str) -> Option<usize> {
        let mut cur = *self.heads.get(&str_hash(key))?;
        while cur != NO_NEXT {
            if let Value::String(k) = &entries[cur as usize].0 {
                if k == key {
                    return Some(cur as usize);
                }
            }
            cur = self.next[cur as usize];
        }
        None
    }
}

/// Insertion-ordered dictionary supporting any hashable key.
#[derive(Debug)]
pub struct StarlarkDict {
    pub entries: Vec<(Value, Value)>,
    pub frozen: bool,
    pub iter_count: usize,
    pub mutability: Arc<Mutability>,
    /// Tracks looked-up keys (`ctx.var` when required config fragments are reported).
    pub observer: Option<KeyObserver>,
    /// Lookup index for string keys of long dicts (see [`StrIndex`]).
    index: OnceLock<StrIndex>,
}

impl Clone for StarlarkDict {
    /// A copy builds its own index on first use: copying the index would cost more than the
    /// lookups that most copies (`dict(d)`, `d | e`) ever make.
    fn clone(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            frozen: self.frozen,
            iter_count: self.iter_count,
            mutability: self.mutability.clone(),
            observer: self.observer.clone(),
            index: OnceLock::new(),
        }
    }
}

impl PartialEq for StarlarkDict {
    fn eq(&self, other: &Self) -> bool {
        if self.entries.len() != other.entries.len() {
            return false;
        }
        for (k, v) in &self.entries {
            match other.position(k).map(|p| &other.entries[p].1) {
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
            frozen: false,
            iter_count: 0,
            mutability: Mutability::create(),
            observer: None,
            index: OnceLock::new(),
        }
    }

    pub fn new_in(mutability: Arc<Mutability>) -> Self {
        Self {
            entries: Vec::new(),
            frozen: false,
            iter_count: 0,
            mutability,
            observer: None,
            index: OnceLock::new(),
        }
    }

    pub fn empty_frozen() -> Self {
        Self {
            entries: Vec::new(),
            frozen: true,
            iter_count: 0,
            mutability: Mutability::immutable(),
            observer: None,
            index: OnceLock::new(),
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

    /// A dict read back from a snapshot.
    pub fn from_decoded(frozen: bool, entries: Vec<(Value, Value)>) -> Self {
        Self {
            entries,
            frozen,
            iter_count: 0,
            mutability: Mutability::create(),
            observer: None,
            index: OnceLock::new(),
        }
    }

    /// The position of `key`, through the string index when the dict is long enough.
    fn position(&self, key: &Value) -> Option<usize> {
        if let Value::String(s) = key {
            if self.entries.len() >= INDEX_MIN_LEN {
                let idx = self.index.get_or_init(|| StrIndex::build(&self.entries));
                return idx.find(&self.entries, s);
            }
        }
        self.entries.iter().position(|(k, _)| k == key)
    }

    /// Forgets the index after a change other than an append.
    fn drop_index(&mut self) {
        self.index = OnceLock::new();
    }

    /// Appends an entry whose key is not in the dict.
    fn push_new(&mut self, key: Value, value: Value) {
        let pos = self.entries.len();
        if let Some(idx) = self.index.get_mut() {
            idx.push(pos, &key);
        }
        self.entries.push((key, value));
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
        self.position(key).map(|p| &self.entries[p].1)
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
            self.push_new(key, value);
            Ok(None)
        }
    }

    pub fn clear(&mut self) -> Result<(), StarlarkError> {
        self.check_mutable()?;
        self.drop_index();
        self.entries.clear();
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
            self.drop_index();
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
        self.drop_index();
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
            self.push_new(key, default.clone());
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
mod tests {
    use super::*;

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    #[test]
    fn indexed_lookups_match_a_scan_through_inserts_overwrites_and_removals() {
        let mut d = StarlarkDict::new();
        for i in 0..40 {
            d.insert(s(&format!("k{i}")), Value::Int(i.into())).unwrap();
            if i % 7 == 0 {
                d.insert(Value::Int(i.into()), s("int")).unwrap();
            }
        }
        // Overwrites keep the position; the index sees the same key.
        assert_eq!(
            d.insert(s("k3"), s("x")).unwrap(),
            Some(Value::Int(3.into()))
        );
        assert_eq!(d.get(&s("k3")), Some(&s("x")));
        assert_eq!(d.get(&s("k39")), Some(&Value::Int(39.into())));
        assert_eq!(d.get(&s("missing")), None);
        assert_eq!(d.get(&Value::Int(14.into())), Some(&s("int")));
        // setdefault appends after the index exists.
        assert_eq!(d.setdefault(s("new"), s("v")).unwrap(), s("v"));
        assert_eq!(d.get(&s("new")), Some(&s("v")));
        assert_eq!(d.setdefault(s("new"), s("w")).unwrap(), s("v"));
        // Removal shifts positions, so lookups after it must still find every key.
        assert_eq!(d.pop(&s("k5"), None).unwrap(), Value::Int(5.into()));
        assert!(!d.contains_key(&s("k5")));
        for i in (0..40).filter(|i| *i != 5 && *i != 3) {
            assert_eq!(
                d.get(&s(&format!("k{i}"))),
                Some(&Value::Int(i.into())),
                "k{i}"
            );
        }
        d.popitem().unwrap();
        assert!(!d.contains_key(&s("k0")));
        assert!(d.contains_key(&s("k1")));
        d.clear().unwrap();
        assert!(!d.contains_key(&s("k1")));
        d.insert(s("again"), s("1")).unwrap();
        assert_eq!(d.get(&s("again")), Some(&s("1")));
        // A clone looks up on its own.
        for i in 0..20 {
            d.insert(s(&format!("c{i}")), Value::Int(i.into())).unwrap();
        }
        let c = d.clone();
        d.insert(s("only_in_original"), s("1")).unwrap();
        assert_eq!(c.get(&s("only_in_original")), None);
        assert_eq!(c.get(&s("c19")), Some(&Value::Int(19.into())));
    }
}
