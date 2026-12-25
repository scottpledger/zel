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
    /// Positions of the entries with simple keys (see `key_hash`) by hash, for dicts big enough that scanning `entries` per
    /// lookup is quadratic. Built on first use and rebuilt when `entries` changed behind it.
    index: std::sync::Mutex<Option<KeyIndex>>,
    pub frozen: bool,
    pub iter_count: usize,
    pub mutability: Arc<Mutability>,
    /// Tracks looked-up keys (`ctx.var` when required config fragments are reported).
    pub observer: Option<KeyObserver>,
}

/// Entries covered by the index, and the positions of those with simple keys by hash.
struct KeyIndex {
    covered: usize,
    by_hash: std::collections::HashMap<u64, Vec<usize>>,
}

impl std::fmt::Debug for KeyIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "KeyIndex({})", self.covered)
    }
}

/// Dicts with fewer entries are scanned.
const INDEX_MIN_ENTRIES: usize = 8;

/// FNV-1a: the index never leaves the process and its keys are short, so a keyed hash would only
/// cost time.
struct Fnv(u64);

impl std::hash::Hasher for Fnv {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// Hash of a key such that equal keys (`Value::eq`, so `1 == 1.0`) hash alike, or `None` for kinds
/// that are only ever scanned for (structs, depsets, functions, tuples holding them, ...). A key
/// of an indexed kind can only equal an entry of an indexed kind, so entries of other kinds need
/// no place in the index.
fn key_hash(key: &Value) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    fn feed(key: &Value, h: &mut Fnv) -> bool {
        match key {
            Value::None => 0u8.hash(h),
            Value::Bool(b) => {
                1u8.hash(h);
                b.hash(h);
            }
            Value::Int(i) => match i.to_i64() {
                Some(i) => {
                    2u8.hash(h);
                    i.hash(h);
                }
                // Only a float can equal an int this large, and then exactly.
                None => {
                    9u8.hash(h);
                    i.to_f64().to_bits().hash(h);
                }
            },
            Value::Float(f) => {
                if f.is_nan() {
                    3u8.hash(h);
                } else if *f == 0.0 {
                    2u8.hash(h);
                    0i64.hash(h);
                } else if f.is_finite() && f.fract() == 0.0 {
                    // Exactly the floats an `i64` can hold: -2^63 up to, not including, 2^63.
                    if *f >= -9_223_372_036_854_775_808.0 && *f < 9_223_372_036_854_775_808.0 {
                        2u8.hash(h);
                        (*f as i64).hash(h);
                    } else {
                        9u8.hash(h);
                        f.to_bits().hash(h);
                    }
                } else {
                    8u8.hash(h);
                    f.to_bits().hash(h);
                }
            }
            Value::String(s) => {
                4u8.hash(h);
                s.hash(h);
            }
            Value::Label(l) => {
                6u8.hash(h);
                l.hash(h);
            }
            Value::Tuple(items) => {
                5u8.hash(h);
                items.len().hash(h);
                return items.iter().all(|item| feed(item, h));
            }
            _ => return false,
        }
        true
    }
    let mut h = Fnv(0xcbf2_9ce4_8422_2325);
    feed(key, &mut h).then(|| h.finish())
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
        let hash = if self.entries.len() < INDEX_MIN_ENTRIES {
            None
        } else {
            key_hash(key)
        };
        let Some(hash) = hash else {
            return self.entries.iter().position(|(k, _)| k == key);
        };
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
                if let Some(h) = key_hash(k) {
                    by_hash.entry(h).or_default().push(i);
                }
            }
            *guard = Some(KeyIndex {
                covered: self.entries.len(),
                by_hash,
            });
        }
        let ix = guard.as_ref().expect("index was just built");
        ix.by_hash
            .get(&hash)?
            .iter()
            .copied()
            .find(|&i| &self.entries[i].0 == key)
    }

    /// Appends an entry whose key is not present, keeping the index current.
    fn push_entry(&mut self, key: Value, value: Value) {
        let at = self.entries.len();
        let hash = key_hash(&key);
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

    fn int(i: i64) -> Value {
        Value::Int(crate::bigint::BigInt::from_i64(i))
    }

    fn filler(d: &mut StarlarkDict) {
        for i in 0..64 {
            d.insert(s(&format!("filler{i}")), Value::None).unwrap();
        }
    }

    #[test]
    fn numbers_labels_and_tuples_keep_starlark_equality() {
        let mut d = StarlarkDict::new();
        filler(&mut d);
        d.insert(int(1), s("int one")).unwrap();
        d.insert(Value::Bool(true), s("true")).unwrap();
        d.insert(int(0), s("zero")).unwrap();
        d.insert(Value::Float(2.5), s("two and a half")).unwrap();
        d.insert(Value::Float(f64::NAN), s("nan")).unwrap();
        let big = crate::bigint::BigInt::from_u64(1).shl_bits(80);
        d.insert(Value::Int(big.clone()), s("2**80")).unwrap();
        let label = |t: &str| Value::Label(zel_cmdline::Label::parse_canonical(t).unwrap());
        d.insert(label("//a:b"), s("label")).unwrap();
        d.insert(Value::Tuple(vec![int(1), s("x")]), s("tuple"))
            .unwrap();
        // Integers near and past the edge of i64 equal the floats of the same value.
        for (i, f) in [
            (i64::MIN, -9_223_372_036_854_775_808.0),
            (9_000_000_000_000_000_000, 9.0e18),
            (i64::MAX - 1023, 9_223_372_036_854_774_784.0),
        ] {
            d.insert(int(i), Value::Bool(true)).unwrap();
            assert_eq!(
                d.get(&Value::Float(f)),
                Some(&Value::Bool(true)),
                "{i} vs {f}"
            );
            assert_eq!(
                d.insert(Value::Float(f), Value::None).unwrap(),
                Some(Value::Bool(true))
            );
            d.pop(&int(i), None).unwrap();
        }
        let two63 = crate::bigint::BigInt::from_u64(1).shl_bits(63);
        d.insert(Value::Int(two63), Value::Bool(true)).unwrap();
        assert_eq!(
            d.get(&Value::Float(9_223_372_036_854_775_808.0)),
            Some(&Value::Bool(true))
        );
        d.pop(&Value::Float(9_223_372_036_854_775_808.0), None)
            .unwrap();
        // 1 == 1.0 and 0 == 0.0 == -0.0, but True is not 1.
        assert_eq!(d.get(&Value::Float(1.0)), Some(&s("int one")));
        assert_eq!(d.get(&Value::Float(-0.0)), Some(&s("zero")));
        assert_eq!(d.get(&Value::Bool(true)), Some(&s("true")));
        assert_eq!(d.get(&Value::Bool(false)), None);
        assert_eq!(d.get(&int(2)), None);
        assert_eq!(d.get(&Value::Float(2.5)), Some(&s("two and a half")));
        assert_eq!(d.get(&Value::Float(f64::NAN)), Some(&s("nan")));
        assert_eq!(d.get(&Value::Float(2f64.powi(80))), Some(&s("2**80")));
        assert_eq!(d.get(&Value::Int(big)), Some(&s("2**80")));
        assert_eq!(d.get(&label("//a:b")), Some(&s("label")));
        assert_eq!(d.get(&label("//a:c")), None);
        assert_eq!(
            d.get(&Value::Tuple(vec![Value::Float(1.0), s("x")])),
            Some(&s("tuple"))
        );
        assert_eq!(d.get(&Value::Tuple(vec![int(1)])), None);
        // Replacing through an equal key keeps the original key and its position.
        d.insert(Value::Float(1.0), s("replaced")).unwrap();
        assert_eq!(d.get(&int(1)), Some(&s("replaced")));
        assert_eq!(d.entries[64].0, int(1));
        assert_eq!(d.len(), 64 + 8);
    }

    #[test]
    fn unhashable_keys_still_error() {
        let mut d = StarlarkDict::new();
        filler(&mut d);
        let list = Value::List(Arc::new(std::sync::Mutex::new(
            crate::types::list::StarlarkList::new(vec![int(1)]),
        )));
        assert!(d.get_checked(&list).is_err());
        assert!(d.contains_key_checked(&list).is_err());
        assert!(d.insert(list, Value::None).is_err());
        assert_eq!(d.len(), 64);
    }
}
