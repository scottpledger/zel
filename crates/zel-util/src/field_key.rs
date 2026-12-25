//! `FieldKey`: an interned, immutable field or attribute name.
//!
//! An `Arc<str>` shared by every equal name, so creating one for a known name is a lookup and a
//! refcount bump and a collection of names costs 16 bytes per name with no allocation per name.
//! It orders, compares and hashes exactly like the `str` it holds and borrows as `str`.

use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::ops::Deref;
use std::sync::{Arc, Mutex};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FieldKey(Arc<str>);

fn global() -> &'static Mutex<HashSet<Arc<str>>> {
    static T: std::sync::OnceLock<Mutex<HashSet<Arc<str>>>> = std::sync::OnceLock::new();
    T.get_or_init(|| Mutex::new(HashSet::new()))
}

thread_local! {
    /// Per-thread view of the table, so the common case of a known name takes no shared lock.
    static LOCAL: RefCell<HashSet<Arc<str>>> = RefCell::new(HashSet::new());
}

impl FieldKey {
    pub fn new(name: &str) -> Self {
        LOCAL.with(|local| {
            if let Some(found) = local.borrow().get(name) {
                return Self(found.clone());
            }
            let shared = {
                let mut all = global()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match all.get(name) {
                    Some(found) => found.clone(),
                    None => {
                        let s: Arc<str> = Arc::from(name);
                        all.insert(s.clone());
                        s
                    }
                }
            };
            local.borrow_mut().insert(shared.clone());
            Self(shared)
        })
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Deref for FieldKey {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for FieldKey {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for FieldKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<&str> for FieldKey {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

impl From<String> for FieldKey {
    fn from(s: String) -> Self {
        Self::new(&s)
    }
}

impl From<&String> for FieldKey {
    fn from(s: &String) -> Self {
        Self::new(s)
    }
}

impl fmt::Debug for FieldKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl fmt::Display for FieldKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&*self.0, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_names_share_one_allocation_and_order_like_strings() {
        let a = FieldKey::new("files");
        let b = FieldKey::from(String::from("files"));
        assert!(Arc::ptr_eq(&a.0, &b.0));
        let mut keys: Vec<FieldKey> = ["z", "B", "a", "_x"].iter().map(|s| (*s).into()).collect();
        keys.sort();
        let got: Vec<&str> = keys.iter().map(FieldKey::as_str).collect();
        assert_eq!(got, ["B", "_x", "a", "z"]);
    }
}
