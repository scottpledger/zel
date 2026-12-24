//! `Interner<T>`: a sharded, thread-safe interner handing out small `Copy` ids.
//!
//! Bazel interns labels, package identifiers and Skyframe keys (`BlazeInterners`) so that equality
//! and hashing are cheap. This is the Rust equivalent: each distinct value gets one [`InternId`], a
//! `u32` that is `Copy`, hashes as an integer and compares without touching the value.
//!
//! The table is shared by all threads and split into shards, each behind its own `RwLock`, so
//! parallel analysis workers rarely contend: a lookup of an already interned value takes one
//! shard's read lock.
//!
//! Ids are handed out in insertion order per shard, so they are **not** ordered like the values
//! and carry no `Ord`. Anything that reaches output must still sort by the value itself.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::sync::{Arc, RwLock};

const SHARD_BITS: u32 = 6;
const SHARDS: usize = 1 << SHARD_BITS;
const MAX_INDEX: u32 = u32::MAX >> SHARD_BITS;

/// A handle to a value interned in an [`Interner<T>`]. Equal ids mean equal values.
pub struct InternId<T>(u32, PhantomData<fn() -> T>);

impl<T> InternId<T> {
    fn new(shard: usize, index: u32) -> Self {
        debug_assert!(shard < SHARDS && index <= MAX_INDEX);
        Self((index << SHARD_BITS) | shard as u32, PhantomData)
    }

    fn shard(self) -> usize {
        (self.0 as usize) & (SHARDS - 1)
    }

    fn index(self) -> usize {
        (self.0 >> SHARD_BITS) as usize
    }

    /// The raw id, for diagnostics. Not stable across runs.
    pub fn as_u32(self) -> u32 {
        self.0
    }
}

impl<T> Clone for InternId<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for InternId<T> {}
impl<T> PartialEq for InternId<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl<T> Eq for InternId<T> {}
impl<T> Hash for InternId<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u32(self.0);
    }
}
impl<T> fmt::Debug for InternId<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "InternId({})", self.0)
    }
}

struct Shard<T> {
    ids: HashMap<Arc<T>, u32>,
    values: Vec<Arc<T>>,
}

/// A sharded, thread-safe interner. See the module docs.
pub struct Interner<T> {
    shards: Box<[RwLock<Shard<T>>]>,
}

impl<T: Eq + Hash> Default for Interner<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Eq + Hash> Interner<T> {
    pub fn new() -> Self {
        let shards = (0..SHARDS)
            .map(|_| {
                RwLock::new(Shard {
                    ids: HashMap::new(),
                    values: Vec::new(),
                })
            })
            .collect();
        Self { shards }
    }

    fn shard_of(value: &T) -> usize {
        let mut h = DefaultHasher::new();
        value.hash(&mut h);
        (h.finish() as usize) & (SHARDS - 1)
    }

    /// Returns the id for `value`, interning a clone of it if it is new.
    pub fn intern(&self, value: &T) -> InternId<T>
    where
        T: Clone,
    {
        let s = Self::shard_of(value);
        if let Some(&i) = self.shards[s].read().unwrap().ids.get(value) {
            return InternId::new(s, i);
        }
        let mut shard = self.shards[s].write().unwrap();
        if let Some(&i) = shard.ids.get(value) {
            return InternId::new(s, i);
        }
        let i = u32::try_from(shard.values.len()).unwrap();
        assert!(i <= MAX_INDEX, "interner shard is full");
        let arc = Arc::new(value.clone());
        shard.values.push(Arc::clone(&arc));
        shard.ids.insert(arc, i);
        InternId::new(s, i)
    }

    /// Returns the interned value for `id`. Panics if `id` came from another interner.
    pub fn get(&self, id: InternId<T>) -> Arc<T> {
        Arc::clone(&self.shards[id.shard()].read().unwrap().values[id.index()])
    }

    /// Number of distinct values interned so far.
    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.read().unwrap().values.len())
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_values_share_an_id_and_round_trip() {
        let i = Interner::<String>::new();
        let a = i.intern(&"//a:b".to_string());
        let b = i.intern(&"//a:c".to_string());
        assert_ne!(a, b);
        assert_eq!(a, i.intern(&"//a:b".to_string()));
        assert_eq!(*i.get(a), "//a:b");
        assert_eq!(*i.get(b), "//a:c");
        assert_eq!(i.len(), 2);
    }

    #[test]
    fn concurrent_interning_agrees() {
        let i = Arc::new(Interner::<u64>::new());
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let i = Arc::clone(&i);
                std::thread::spawn(move || (0..2000u64).map(|n| i.intern(&n)).collect::<Vec<_>>())
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        for r in &results[1..] {
            assert_eq!(r, &results[0]);
        }
        assert_eq!(i.len(), 2000);
        for (n, id) in results[0].iter().enumerate() {
            assert_eq!(*i.get(*id), n as u64);
        }
    }
}
