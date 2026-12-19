//! Repository contents cache.
//!
//! Stores the contents of fetched repositories across workspaces, keyed by the
//! hash of predeclared repository rule inputs (transitive bzl digest, rule attributes,
//! client environment variables, etc.).
//! Mirrors Bazel's `com.google.devtools.build.lib.bazel.repository.cache.LocalRepoContentsCache`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const RECORDED_INPUTS_SUFFIX: &str = ".recorded_inputs";
pub const LOCK_PATH: &str = "gc_lock";
pub const TRASH_PATH: &str = "_trash";

#[derive(Clone, Debug)]
pub struct CandidateRepo {
    pub recorded_inputs_file: PathBuf,
    pub contents_dir: PathBuf,
}

impl CandidateRepo {
    pub fn from_recorded_inputs_file(path: &Path) -> Option<Self> {
        let file_name = path.file_name()?.to_string_lossy();
        if !file_name.ends_with(RECORDED_INPUTS_SUFFIX) {
            return None;
        }
        let base_name = &file_name[..file_name.len() - RECORDED_INPUTS_SUFFIX.len()];
        let contents_dir = path.with_file_name(base_name);
        Some(Self {
            recorded_inputs_file: path.to_path_buf(),
            contents_dir,
        })
    }

    /// Updates the mtime of the recorded inputs file to delay GC.
    pub fn touch(&self) {
        let now = filetime::FileTime::now();
        let _ = filetime::set_file_mtime(&self.recorded_inputs_file, now);
    }
}

/// Idle garbage-collection settings for one output base (`--repo_contents_cache_gc_max_age` and
/// `--repo_contents_cache_gc_idle_delay`), scheduled by the server once it has been idle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdleGcConfig {
    pub cache_path: PathBuf,
    pub max_age: Duration,
    pub idle_delay: Duration,
}

type IdleGcRegistry = std::sync::Mutex<std::collections::HashMap<PathBuf, IdleGcConfig>>;

fn idle_gc_registry() -> &'static IdleGcRegistry {
    static R: std::sync::OnceLock<IdleGcRegistry> = std::sync::OnceLock::new();
    R.get_or_init(Default::default)
}

/// Shared `gc_lock` leases held by the running command of each output base, with the cache path
/// they cover. While a command runs, its `external/*` repositories stay symlinked into the shared
/// cache, so no other daemon's idle GC may evict them (their exclusive, non-blocking lock attempt
/// then skips).
type LeaseMap = std::collections::HashMap<PathBuf, Vec<(PathBuf, GcLock)>>;

fn gc_leases() -> &'static std::sync::Mutex<LeaseMap> {
    static L: std::sync::OnceLock<std::sync::Mutex<LeaseMap>> = std::sync::OnceLock::new();
    L.get_or_init(Default::default)
}

fn managed_scopes() -> &'static std::sync::Mutex<std::collections::HashSet<PathBuf>> {
    static M: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    M.get_or_init(Default::default)
}

/// Marks whether an outer scope (the server's command dispatch) owns the lease lifetime of
/// `output_base`; inner entry points then leave releasing to it.
pub fn set_lease_managed(output_base: &Path, managed: bool) {
    if let Ok(mut m) = managed_scopes().lock() {
        if managed {
            m.insert(output_base.to_path_buf());
        } else {
            m.remove(output_base);
        }
    }
}

/// Whether an outer scope owns the lease lifetime of `output_base`.
pub fn lease_managed(output_base: &Path) -> bool {
    managed_scopes()
        .lock()
        .is_ok_and(|m| m.contains(output_base))
}

/// Leases every repo contents cache that `external_dir`'s repository symlinks still point into
/// (a cache switched away from by `--repo_contents_cache` keeps backing reused repositories).
pub fn acquire_leases_for_linked_caches(output_base: &Path, external_dir: &Path) {
    let Ok(rd) = fs::read_dir(external_dir) else {
        return;
    };
    let mut seen = std::collections::HashSet::new();
    for e in rd.flatten() {
        let Ok(target) = fs::read_link(e.path()) else {
            continue;
        };
        // `<cache>/<predeclared hash>/<repo dir>`
        let Some(cache) = target.parent().and_then(Path::parent) else {
            continue;
        };
        if cache.join(LOCK_PATH).is_file() && seen.insert(cache.to_path_buf()) {
            let _ = acquire_gc_lease(output_base, cache);
        }
    }
}

/// Releases every cache lease of `output_base` (end of its command).
pub fn release_gc_lease(output_base: &Path) {
    if let Ok(mut m) = gc_leases().lock() {
        m.remove(output_base);
    }
}

/// Adds a shared lease on `cache_path` to the running command of `output_base`. Leases on the
/// caches of earlier commands stay: reused `external/*` repositories may still link into them.
/// Returns `false` when the cache cannot be leased (the caller may then not rely on it).
pub fn acquire_gc_lease(output_base: &Path, cache_path: &Path) -> bool {
    if gc_leases().lock().is_ok_and(|m| {
        m.get(output_base)
            .is_some_and(|v| v.iter().any(|(p, _)| p == cache_path))
    }) {
        return true;
    }
    match GcLock::acquire(cache_path, false, true) {
        Ok(Some(lease)) => {
            if let Ok(mut m) = gc_leases().lock() {
                m.entry(output_base.to_path_buf())
                    .or_default()
                    .push((cache_path.to_path_buf(), lease));
            }
            true
        }
        _ => {
            eprintln!(
                "WARNING: could not take a lease on repository contents cache {}; background cleanup by other servers may evict repositories in use",
                cache_path.display()
            );
            false
        }
    }
}

/// Records (or, with `None`, clears) the idle GC settings of `output_base`. Recording also takes
/// a shared lease on the cache until [`release_gc_lease`] so concurrent idle GCs of other output
/// bases cannot evict repositories this command is using. Clearing leaves a held lease alone.
pub fn register_idle_gc(output_base: &Path, cfg: Option<IdleGcConfig>) {
    if let Some(c) = &cfg {
        let _ = acquire_gc_lease(output_base, &c.cache_path);
    }
    if let Ok(mut map) = idle_gc_registry().lock() {
        match cfg {
            Some(c) => {
                map.insert(output_base.to_path_buf(), c);
            }
            None => {
                map.remove(output_base);
            }
        }
    }
}

pub fn idle_gc_config(output_base: &Path) -> Option<IdleGcConfig> {
    idle_gc_registry()
        .lock()
        .ok()
        .and_then(|m| m.get(output_base).cloned())
}

pub struct RepoContentsCache {
    path: PathBuf,
}

/// RAII advisory lock on `<repo_contents_cache>/gc_lock`. Cache users hold it shared while they read
/// or write entries; GC holds it exclusively (Bazel's `LocalRepoContentsCache` lock protocol).
struct GcLock {
    _file: fs::File,
}

impl GcLock {
    fn acquire(dir: &Path, exclusive: bool, blocking: bool) -> io::Result<Option<GcLock>> {
        fs::create_dir_all(dir)?;
        let lock_path = dir.join(LOCK_PATH);
        let file = match fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
        {
            Ok(f) => f,
            // A cache this user can read but not write (e.g. owned by another user) can still be
            // leased: advisory shared locks only need a readable file.
            Err(_) if !exclusive => fs::File::open(&lock_path)?,
            Err(e) => return Err(e),
        };
        if sys_lock(&file, exclusive, blocking)? {
            Ok(Some(GcLock { _file: file }))
        } else {
            Ok(None)
        }
    }
}

// The OS lock is released when the file handle is closed on drop.

#[cfg(unix)]
fn sys_lock(file: &fs::File, exclusive: bool, blocking: bool) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    let mut op = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    if !blocking {
        op |= libc::LOCK_NB;
    }
    loop {
        // SAFETY: the descriptor is valid for the lifetime of `file`.
        if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(err),
        }
    }
}

#[cfg(windows)]
fn sys_lock(file: &fs::File, exclusive: bool, blocking: bool) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut core::ffi::c_void,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            h_file: *mut core::ffi::c_void,
            dw_flags: u32,
            dw_reserved: u32,
            n_low: u32,
            n_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
    }
    let mut flags = 0u32;
    if !blocking {
        flags |= 1; // LOCKFILE_FAIL_IMMEDIATELY
    }
    if exclusive {
        flags |= 2; // LOCKFILE_EXCLUSIVE_LOCK
    }
    let mut ov = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: std::ptr::null_mut(),
    };
    // SAFETY: the handle is valid for the lifetime of `file`; `ov` outlives the call.
    let ok = unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut ov) };
    if ok != 0 {
        Ok(true)
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(33) {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn sys_lock(_file: &fs::File, _exclusive: bool, _blocking: bool) -> io::Result<bool> {
    Ok(true)
}

/// How a garbage-collection pass ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcOutcome {
    Completed,
    /// Stopped early because cancellation was requested.
    Cancelled,
    /// Another process holds the cache lock, or there is no cache yet.
    Skipped,
}

impl RepoContentsCache {
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn ensure_trash_dir(&self) -> io::Result<PathBuf> {
        let trash = self.path.join(TRASH_PATH);
        fs::create_dir_all(&trash)?;
        Ok(trash)
    }

    /// Returns candidate repos for the given predeclared input hash, sorted by descending mtime.
    pub fn get_candidate_repos(&self, predeclared_input_hash: &str) -> Vec<CandidateRepo> {
        // Reads never create the cache directory (an absent cache has nothing to race with GC).
        let _lock = if self.path.is_dir() {
            GcLock::acquire(&self.path, false, true).ok().flatten()
        } else {
            None
        };
        let entry_dir = self.path.join(predeclared_input_hash);
        let entries = match fs::read_dir(&entry_dir) {
            Ok(e) => e,
            Err(_) => return Vec::new(),
        };

        let mut candidates = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(cand) = CandidateRepo::from_recorded_inputs_file(&path) {
                if cand.contents_dir.exists() {
                    candidates.push(cand);
                }
            }
        }

        candidates.sort_by(|a, b| {
            let mtime_a = fs::metadata(&a.recorded_inputs_file)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let mtime_b = fs::metadata(&b.recorded_inputs_file)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            mtime_b.cmp(&mtime_a)
        });

        candidates
    }

    /// Moves or copies a freshly fetched repository into the repo contents cache.
    pub fn move_to_cache(
        &self,
        fetched_repo_dir: &Path,
        fetched_marker_file: &Path,
        predeclared_input_hash: &str,
    ) -> io::Result<CandidateRepo> {
        let _lock = GcLock::acquire(&self.path, false, true)?;
        let entry_dir = self.path.join(predeclared_input_hash);
        fs::create_dir_all(&entry_dir)?;

        let uuid = generate_uuid();
        let cache_repo_dir = entry_dir.join(&uuid);
        let cache_recorded_inputs = entry_dir.join(format!("{uuid}{RECORDED_INPUTS_SUFFIX}"));

        // Copy or move fetched_repo_dir to cache_repo_dir
        if fs::rename(fetched_repo_dir, &cache_repo_dir).is_err() {
            fs::create_dir_all(&cache_repo_dir)?;
            copy_dir_recursive(fetched_repo_dir, &cache_repo_dir)?;
            let _ = remove_dir_all(fetched_repo_dir);
        }

        // Copy marker content to recorded inputs
        if fetched_marker_file.exists() {
            fs::copy(fetched_marker_file, &cache_recorded_inputs)?;
        } else {
            fs::write(&cache_recorded_inputs, predeclared_input_hash)?;
        }

        // Link fetched_repo_dir to the canonical cache_repo_dir so relative, non-canonical, or
        // Windows forward-slash/drive-relative paths (e.g. `/tmp/...`) never produce dangling
        // symlinks or NTFS reparse points.
        let link_target =
            crate::canonical_no_unc(&cache_repo_dir).unwrap_or_else(|_| cache_repo_dir.clone());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&link_target, fetched_repo_dir)?;
        }
        #[cfg(windows)]
        {
            let linked =
                zel_vfs::create_directory_junction_or_symlink(&link_target, fetched_repo_dir)
                    .is_ok()
                    && fetched_repo_dir.exists();
            if !linked {
                let _ = crate::fetch::remove_any(fetched_repo_dir);
                copy_dir_recursive(&cache_repo_dir, fetched_repo_dir)?;
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            copy_dir_recursive(&cache_repo_dir, fetched_repo_dir)?;
        }

        Ok(CandidateRepo {
            recorded_inputs_file: cache_recorded_inputs,
            contents_dir: cache_repo_dir,
        })
    }

    /// Garbage collection: deletes entries older than `max_age` as well as identical duplicate entries.
    pub fn run_gc(&self, max_age: Duration) -> io::Result<()> {
        self.run_gc_cancellable(max_age, None).map(|_| ())
    }

    /// Like [`run_gc`](Self::run_gc), but stops early (keeping everything not yet visited) once
    /// `cancel` is set, so an idle-time pass never holds the exclusive lock against new work.
    pub fn run_gc_cancellable(
        &self,
        max_age: Duration,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> io::Result<GcOutcome> {
        let cancelled = || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::SeqCst));
        if !self.path.exists() {
            return Ok(GcOutcome::Skipped);
        }
        // Exclude concurrent cache users; if another process is using or collecting the cache, skip.
        let Some(lock) = GcLock::acquire(&self.path, true, false)? else {
            return Ok(GcOutcome::Skipped);
        };
        let cutoff = if max_age.is_zero() {
            None
        } else {
            Some(
                SystemTime::now()
                    .checked_sub(max_age)
                    .unwrap_or(SystemTime::UNIX_EPOCH),
            )
        };

        // A private per-pass trash: only this directory is deleted after the lock is released.
        let trash_dir = self.path.join(format!("{TRASH_PATH}-{}", generate_uuid()));
        fs::create_dir_all(&trash_dir)?;
        // Leftovers of an interrupted pass are moved (a cheap rename) into this pass's trash, so
        // their slow deletion also happens after the lock is released.
        if let Ok(rd) = fs::read_dir(&self.path) {
            for e in rd.flatten() {
                let p = e.path();
                if p != trash_dir && e.file_name().to_string_lossy().starts_with(TRASH_PATH) {
                    let target = trash_dir.join(generate_uuid());
                    if fs::rename(&p, &target).is_err() {
                        // Another pass may be deleting it right now; leave it to them.
                    }
                }
            }
        }
        let mut seen_hashes = std::collections::HashSet::new();

        let entries = match fs::read_dir(&self.path) {
            Ok(e) => e,
            Err(_) => return Ok(GcOutcome::Skipped),
        };

        for entry in entries.flatten() {
            if cancelled() {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if !ft.is_dir() || ft.is_symlink() || name.starts_with(TRASH_PATH) || name == LOCK_PATH
            {
                continue;
            }

            let sub_entries = match fs::read_dir(&path) {
                Ok(s) => s,
                Err(_) => continue,
            };

            let mut candidates: Vec<(SystemTime, CandidateRepo)> = Vec::new();
            for sub in sub_entries.flatten() {
                let Ok(sft) = sub.file_type() else {
                    continue;
                };
                if sft.is_symlink() {
                    continue;
                }
                let p = sub.path();
                if let Some(cand) = CandidateRepo::from_recorded_inputs_file(&p) {
                    let mtime = fs::symlink_metadata(&cand.recorded_inputs_file)
                        .and_then(|m| m.modified())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    candidates.push((mtime, cand));
                }
            }
            // Newest-mtime-first so the freshest live copy wins deduplication.
            candidates.sort_by_key(|a| std::cmp::Reverse(a.0));

            for (mtime, cand) in candidates {
                if cancelled() {
                    break;
                }
                let is_expired = cutoff.is_some_and(|c| mtime < c);
                let is_duplicate = if is_expired {
                    false
                } else {
                    let content = fs::read(&cand.recorded_inputs_file).unwrap_or_default();
                    let content_hash = crate::hash::sha256_hex(&content);
                    !seen_hashes.insert(content_hash)
                };

                if is_expired || is_duplicate {
                    let _ = fs::remove_file(&cand.recorded_inputs_file);
                    let trash_target = trash_dir.join(generate_uuid());
                    if fs::rename(&cand.contents_dir, &trash_target).is_err() {
                        let _ = remove_dir_all(&cand.contents_dir);
                    }
                }
            }
        }

        // Everything evictable has been renamed into the trash; release the lock before the
        // (slow) recursive delete so cache users are not blocked behind it.
        // Sampled before the slow delete: a later cancel request does not make this pass partial.
        let was_cancelled = cancelled();
        drop(lock);
        let _ = remove_dir_all(&trash_dir);
        Ok(if was_cancelled {
            GcOutcome::Cancelled
        } else {
            GcOutcome::Completed
        })
    }
}

fn generate_uuid() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let cnt = COUNTER.fetch_add(1, Ordering::Relaxed);
    let t = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{t:016x}-{cnt:08x}")
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    if !dst.exists() {
        fs::create_dir_all(dst)?;
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_p = entry.path();
        let dst_p = dst.join(entry.file_name());
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_dir_recursive(&src_p, &dst_p)?;
        } else if ty.is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&src_p)?;
                let _ = std::os::unix::fs::symlink(target, &dst_p);
            }
            #[cfg(not(unix))]
            {
                let _ = fs::copy(&src_p, &dst_p);
            }
        } else {
            fs::copy(&src_p, &dst_p)?;
        }
    }
    Ok(())
}

fn remove_dir_all(path: &Path) -> io::Result<()> {
    crate::fetch::remove_any(path)
}

mod filetime {
    use std::fs::File;
    use std::io;
    use std::path::Path;
    use std::time::SystemTime;

    pub struct FileTime(pub SystemTime);
    impl FileTime {
        pub fn now() -> Self {
            Self(SystemTime::now())
        }
    }

    pub fn set_file_mtime(path: &Path, mtime: FileTime) -> io::Result<()> {
        // Opening in write mode (without truncating) is enough to set the modification time.
        File::options()
            .write(true)
            .open(path)?
            .set_modified(mtime.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs GC until it completes (up to ~2s). `flock` locks live on the open file description,
    /// so a child that a concurrently running test forks while the lock is open keeps it until
    /// it execs; the first GC after a release can therefore briefly see a busy lock and skip.
    fn run_gc_until_completed(cache: &RepoContentsCache, max_age: Duration) -> GcOutcome {
        let mut outcome = GcOutcome::Skipped;
        for _ in 0..400 {
            outcome = cache.run_gc_cancellable(max_age, None).unwrap();
            if outcome != GcOutcome::Skipped {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        outcome
    }

    #[test]
    fn gc_skips_while_cache_user_holds_shared_lock() {
        let root = std::env::temp_dir().join(format!("zel-rcc-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let bucket = root.join("k");
        let dir = bucket.join("aaaa0001");
        fs::create_dir_all(&dir).unwrap();
        fs::write(bucket.join("aaaa0001.recorded_inputs"), "x").unwrap();
        let cache = RepoContentsCache::new(&root);

        let held = GcLock::acquire(&root, false, true).unwrap().unwrap();
        // Zero max_age keeps everything except duplicates; use a tiny age to force expiry.
        std::thread::sleep(Duration::from_millis(20));
        cache.run_gc(Duration::from_millis(1)).unwrap();
        assert!(
            dir.exists(),
            "GC must not evict while a user holds the lock"
        );
        drop(held);
        run_gc_until_completed(&cache, Duration::from_millis(1));
        assert!(!dir.exists(), "GC runs once the lock is released");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gc_retains_newest_duplicate_and_expired_entry_does_not_evict_live() {
        let root = std::env::temp_dir().join(format!("zel-rcc-gc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let cache = RepoContentsCache::new(&root);

        let bucket = root.join("predeclared_key_abc");
        let old_dir = bucket.join("aaaa0001");
        let new_dir = bucket.join("bbbb0002");
        fs::create_dir_all(&old_dir).unwrap();
        fs::write(bucket.join("aaaa0001.recorded_inputs"), "hash-same\n").unwrap();
        // Ensure distinct mtime so `bbbb0002.recorded_inputs` is strictly newer.
        std::thread::sleep(Duration::from_millis(20));
        fs::create_dir_all(&new_dir).unwrap();
        fs::write(bucket.join("bbbb0002.recorded_inputs"), "hash-same\n").unwrap();

        cache.run_gc(Duration::from_secs(3600)).unwrap();
        assert!(!old_dir.exists(), "older duplicate should be GC-removed");
        assert!(new_dir.exists(), "newest duplicate must be retained");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn move_to_cache_creates_resolving_link_for_non_canonical_cache_path() {
        let base = std::env::temp_dir().join(format!(
            "zel-rcc-link-{}-{}",
            std::process::id(),
            generate_uuid()
        ));
        let _ = fs::remove_dir_all(&base);
        let cache_dir = base.join("cache_dir");
        let ext_dir = base.join("ob").join("external");
        let fetched_dir = ext_dir.join("platforms");
        let marker = ext_dir.join("@platforms.marker");
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(&fetched_dir).unwrap();
        fs::write(fetched_dir.join("BUILD"), "# platforms\n").unwrap();
        fs::write(&marker, "hash123\n").unwrap();

        // Use a non-canonical path containing `..` (and on Windows also forward slashes)
        // to verify `move_to_cache` canonicalizes the link target instead of writing a
        // broken/dangling symlink.
        let non_canonical_cache = base.join("ob").join("..").join("cache_dir");
        let cache = RepoContentsCache::new(&non_canonical_cache);
        let cand = cache
            .move_to_cache(&fetched_dir, &marker, "hash123")
            .unwrap();

        assert!(
            fetched_dir.exists(),
            "linked repo dir must exist and resolve after move_to_cache"
        );
        assert_eq!(
            fs::read_to_string(fetched_dir.join("BUILD")).unwrap(),
            "# platforms\n"
        );
        assert!(cand.contents_dir.exists());

        // Removing the linked repo dir must leave the cached contents intact.
        remove_dir_all(&fetched_dir).unwrap();
        assert!(!fetched_dir.exists());
        assert_eq!(
            fs::read_to_string(cand.contents_dir.join("BUILD")).unwrap(),
            "# platforms\n"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn idle_gc_config_registry_round_trips() {
        let ob = PathBuf::from("/tmp/zel-idle-gc-registry-test");
        assert_eq!(idle_gc_config(&ob), None);
        let cfg = IdleGcConfig {
            cache_path: PathBuf::from("/tmp/cache"),
            max_age: Duration::from_secs(60),
            idle_delay: Duration::from_secs(5),
        };
        register_idle_gc(&ob, Some(cfg.clone()));
        assert_eq!(idle_gc_config(&ob), Some(cfg));
        register_idle_gc(&ob, None);
        assert_eq!(idle_gc_config(&ob), None);
    }

    #[test]
    fn command_lease_blocks_other_output_bases_gc_until_released() {
        let base = std::env::temp_dir().join(format!("zel-rcc-lease-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let entry = base.join("hash1");
        fs::create_dir_all(entry.join("repo")).unwrap();
        let marker = entry.join("repo.recorded_inputs");
        fs::write(&marker, "x").unwrap();
        fs::File::options()
            .write(true)
            .open(&marker)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(100_000))
            .unwrap();
        let ob = PathBuf::from("/tmp/zel-lease-test-ob");
        register_idle_gc(
            &ob,
            Some(IdleGcConfig {
                cache_path: base.clone(),
                max_age: Duration::from_secs(1),
                idle_delay: Duration::from_secs(1),
            }),
        );
        let cache = RepoContentsCache::new(&base);
        assert_eq!(
            cache
                .run_gc_cancellable(Duration::from_secs(1), None)
                .unwrap(),
            GcOutcome::Skipped
        );
        assert!(entry.join("repo").exists());
        release_gc_lease(&ob);
        assert_eq!(
            run_gc_until_completed(&cache, Duration::from_secs(1)),
            GcOutcome::Completed
        );
        assert!(!entry.join("repo").exists());
        register_idle_gc(&ob, None);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cancelled_gc_keeps_entries() {
        let base = std::env::temp_dir().join(format!("zel-rcc-cancel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let entry = base.join("hash1");
        fs::create_dir_all(entry.join("repo")).unwrap();
        let marker = entry.join("repo.recorded_inputs");
        fs::write(&marker, "x").unwrap();
        // Expired, so only the cancellation keeps it.
        fs::File::options()
            .write(true)
            .open(&marker)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(100_000))
            .unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let cache = RepoContentsCache::new(&base);
        cache
            .run_gc_cancellable(Duration::from_secs(1), Some(&cancel))
            .unwrap();
        assert!(entry.join("repo").exists());
        cache
            .run_gc_cancellable(Duration::from_secs(1), None)
            .unwrap();
        assert!(!entry.join("repo").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn touch_updates_marker_mtime_and_protects_from_gc() {
        let base = std::env::temp_dir().join(format!("zel-rcc-touch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let entry = base.join("hash1");
        fs::create_dir_all(entry.join("repo")).unwrap();
        let marker = entry.join("repo.recorded_inputs");
        fs::write(&marker, "x").unwrap();
        let old = SystemTime::now() - Duration::from_secs(100_000);
        fs::File::options()
            .write(true)
            .open(&marker)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let cand = CandidateRepo::from_recorded_inputs_file(&marker).unwrap();
        cand.touch();
        let age = SystemTime::now()
            .duration_since(fs::metadata(&marker).unwrap().modified().unwrap())
            .unwrap();
        assert!(age < Duration::from_secs(60), "{age:?}");
        RepoContentsCache::new(&base)
            .run_gc(Duration::from_secs(3600))
            .unwrap();
        assert!(entry.join("repo").exists());
        let _ = fs::remove_dir_all(&base);
    }
}
