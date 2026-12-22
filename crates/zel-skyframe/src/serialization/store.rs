//! Fingerprint-keyed byte storage (`FingerprintValueStore`) and its usage statistics.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A 32-byte content fingerprint (`PackedFingerprint`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Fingerprint(pub [u8; 32]);

impl Fingerprint {
    pub fn of(bytes: &[u8]) -> Self {
        Self(zel_util::sha256::digest(bytes))
    }

    pub fn to_hex(&self) -> String {
        zel_util::to_hex(&self.0)
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({})", self.to_hex())
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Store failure other than a plain miss.
#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    Remote(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Remote(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Usage statistics (`FingerprintValueStore.Stats`), reported through BEP's
/// `RemoteAnalysisCacheStatistics`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub value_bytes_received: u64,
    pub value_bytes_sent: u64,
    pub key_bytes_sent: u64,
    pub entries_written: u64,
    pub entries_found: u64,
    pub entries_not_found: u64,
    pub get_batches: u64,
    pub set_batches: u64,
}

/// Fingerprint keyed bytes storage system.
pub trait FingerprintValueStore: Send + Sync {
    /// Associates `fingerprint` with `bytes`. Callers should deduplicate puts.
    fn put(&self, fingerprint: &Fingerprint, bytes: &[u8]) -> Result<(), StoreError>;

    /// Retrieves the bytes for `fingerprint`; `Ok(None)` is a plain miss.
    fn get(&self, fingerprint: &Fingerprint) -> Result<Option<Vec<u8>>, StoreError>;

    fn stats(&self) -> StoreStats {
        StoreStats::default()
    }
}

/// Atomic counters backing [`StoreStats`], shared by store implementations.
#[derive(Default)]
pub struct StatsRecorder {
    value_bytes_received: AtomicU64,
    value_bytes_sent: AtomicU64,
    key_bytes_sent: AtomicU64,
    entries_written: AtomicU64,
    entries_found: AtomicU64,
    entries_not_found: AtomicU64,
    get_batches: AtomicU64,
    set_batches: AtomicU64,
}

impl StatsRecorder {
    pub fn record_put(&self, value_len: usize) {
        self.value_bytes_sent
            .fetch_add(value_len as u64, Ordering::Relaxed);
        self.key_bytes_sent.fetch_add(32, Ordering::Relaxed);
        self.entries_written.fetch_add(1, Ordering::Relaxed);
        self.set_batches.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_get(&self, found: Option<usize>) {
        self.key_bytes_sent.fetch_add(32, Ordering::Relaxed);
        self.get_batches.fetch_add(1, Ordering::Relaxed);
        match found {
            Some(len) => {
                self.value_bytes_received
                    .fetch_add(len as u64, Ordering::Relaxed);
                self.entries_found.fetch_add(1, Ordering::Relaxed);
            }
            None => {
                self.entries_not_found.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn snapshot(&self) -> StoreStats {
        let load = |a: &AtomicU64| a.load(Ordering::Relaxed);
        StoreStats {
            value_bytes_received: load(&self.value_bytes_received),
            value_bytes_sent: load(&self.value_bytes_sent),
            key_bytes_sent: load(&self.key_bytes_sent),
            entries_written: load(&self.entries_written),
            entries_found: load(&self.entries_found),
            entries_not_found: load(&self.entries_not_found),
            get_batches: load(&self.get_batches),
            set_batches: load(&self.set_batches),
        }
    }
}

/// `InMemoryFingerprintValueStore`.
#[derive(Default)]
pub struct InMemoryFingerprintValueStore {
    map: Mutex<HashMap<Fingerprint, Vec<u8>>>,
    stats: StatsRecorder,
}

impl InMemoryFingerprintValueStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn len(&self) -> usize {
        self.map.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl FingerprintValueStore for InMemoryFingerprintValueStore {
    fn put(&self, fingerprint: &Fingerprint, bytes: &[u8]) -> Result<(), StoreError> {
        self.stats.record_put(bytes.len());
        self.map
            .lock()
            .unwrap()
            .insert(*fingerprint, bytes.to_vec());
        Ok(())
    }

    fn get(&self, fingerprint: &Fingerprint) -> Result<Option<Vec<u8>>, StoreError> {
        let found = self.map.lock().unwrap().get(fingerprint).cloned();
        self.stats.record_get(found.as_ref().map(Vec::len));
        Ok(found)
    }

    fn stats(&self) -> StoreStats {
        self.stats.snapshot()
    }
}

/// Directory-backed store: one file per fingerprint, written atomically. Doubles as the local
/// tier of a remote store and as the backend for shared-filesystem caches.
pub struct DiskFingerprintValueStore {
    root: PathBuf,
    stats: StatsRecorder,
}

impl DiskFingerprintValueStore {
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            stats: StatsRecorder::default(),
        })
    }

    fn path(&self, fingerprint: &Fingerprint) -> PathBuf {
        let hex = fingerprint.to_hex();
        self.root.join(&hex[..2]).join(&hex[2..])
    }
}

impl FingerprintValueStore for DiskFingerprintValueStore {
    fn put(&self, fingerprint: &Fingerprint, bytes: &[u8]) -> Result<(), StoreError> {
        let path = self.path(fingerprint);
        std::fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        std::fs::write(&tmp, bytes)?;
        if let Err(first) = std::fs::rename(&tmp, &path) {
            // Windows cannot rename onto an existing file: replace it explicitly so a
            // re-upload of the same fingerprint takes effect.
            let replaced = std::fs::remove_file(&path)
                .and_then(|()| std::fs::rename(&tmp, &path))
                .is_ok();
            if !replaced {
                let _ = std::fs::remove_file(&tmp);
                return Err(first.into());
            }
        }
        self.stats.record_put(bytes.len());
        Ok(())
    }

    fn get(&self, fingerprint: &Fingerprint) -> Result<Option<Vec<u8>>, StoreError> {
        match std::fs::read(self.path(fingerprint)) {
            Ok(bytes) => {
                self.stats.record_get(Some(bytes.len()));
                Ok(Some(bytes))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.stats.record_get(None);
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn stats(&self) -> StoreStats {
        self.stats.snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_hex_is_lowercase_zero_padded() {
        let mut bytes = [0u8; 32];
        bytes[0] = 0x0a;
        bytes[1] = 0xff;
        bytes[31] = 0x01;
        let hex = Fingerprint(bytes).to_hex();
        assert_eq!(hex.len(), 64);
        assert!(hex.starts_with("0aff"));
        assert!(hex.ends_with("01"));
        // Same as the old `{:02x}` formatting for every byte value.
        for b in 0..=255u8 {
            let mut f = [0u8; 32];
            f[0] = b;
            assert_eq!(&Fingerprint(f).to_hex()[..2], format!("{b:02x}"));
        }
    }

    fn exercise(store: &dyn FingerprintValueStore) {
        let key = Fingerprint::of(b"key");
        assert!(store.get(&key).unwrap().is_none());
        store.put(&key, b"value").unwrap();
        assert_eq!(store.get(&key).unwrap().as_deref(), Some(&b"value"[..]));
        let stats = store.stats();
        assert_eq!(stats.entries_written, 1);
        assert_eq!(stats.entries_found, 1);
        assert_eq!(stats.entries_not_found, 1);
        assert_eq!(stats.value_bytes_sent, 5);
        assert_eq!(stats.value_bytes_received, 5);
    }

    #[test]
    fn in_memory_store() {
        exercise(&*InMemoryFingerprintValueStore::new());
    }

    #[test]
    fn disk_store() {
        let dir = std::env::temp_dir().join(format!("zel-fpstore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        exercise(&DiskFingerprintValueStore::open(&dir).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_store_replaces_existing_entries() {
        let dir = std::env::temp_dir().join(format!("zel-fpstore-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = DiskFingerprintValueStore::open(&dir).unwrap();
        let fp = Fingerprint::of(b"key");
        store.put(&fp, b"old").unwrap();
        store.put(&fp, b"new").unwrap();
        assert_eq!(store.get(&fp).unwrap().as_deref(), Some(&b"new"[..]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
