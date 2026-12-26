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

//! `SharedVec`: a copy-on-write `Vec` whose clones share one allocation.
//!
//! A configured target after an aspect holds the same actions as the target it decorates plus its
//! own, and every such copy used to duplicate the whole action list. Reads go through `Deref`; a
//! mutation through `DerefMut` copies the elements only when the allocation is still shared.

use std::ops::{Deref, DerefMut};
use std::sync::Arc;

#[derive(Debug)]
pub struct SharedVec<T>(Arc<Vec<T>>);

impl<T> SharedVec<T> {
    pub fn new() -> Self {
        Self(Arc::new(Vec::new()))
    }

    /// Empties the vector without copying a shared allocation first.
    pub fn clear(&mut self) {
        if Arc::strong_count(&self.0) == 1 {
            if let Some(v) = Arc::get_mut(&mut self.0) {
                v.clear();
                return;
            }
        }
        self.0 = Arc::new(Vec::new());
    }
}

impl<T> Default for SharedVec<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Clone for SharedVec<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Deref for SharedVec<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Vec<T> {
        &self.0
    }
}

impl<T: Clone> DerefMut for SharedVec<T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        Arc::make_mut(&mut self.0)
    }
}

impl<T> From<Vec<T>> for SharedVec<T> {
    fn from(v: Vec<T>) -> Self {
        Self(Arc::new(v))
    }
}

impl<T: PartialEq> PartialEq for SharedVec<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

impl<T: Eq> Eq for SharedVec<T> {}

impl<'a, T> IntoIterator for &'a SharedVec<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<T: Clone> IntoIterator for SharedVec<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        Arc::try_unwrap(self.0)
            .unwrap_or_else(|a| (*a).clone())
            .into_iter()
    }
}

impl<T> FromIterator<T> for SharedVec<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        Self(Arc::new(iter.into_iter().collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_until_written() {
        let mut a: SharedVec<String> = vec!["x".to_string()].into();
        let b = a.clone();
        assert!(Arc::ptr_eq(&a.0, &b.0));
        a.push("y".to_string());
        assert_eq!(a.len(), 2);
        assert_eq!(b.len(), 1);
        assert!(!Arc::ptr_eq(&a.0, &b.0));
    }

    #[test]
    fn clear_leaves_other_copies_alone() {
        let mut a: SharedVec<u8> = vec![1, 2].into();
        let b = a.clone();
        a.clear();
        assert!(a.is_empty());
        assert_eq!(&**b, &[1, 2]);
    }
}
