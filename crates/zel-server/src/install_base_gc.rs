//! `InstallBaseGarbageCollector`: while the server is idle it reclaims install bases that no
//! client has used for `--experimental_install_base_gc_max_age`.
//!
//! Install bases are 32-hex-digit directories next to the server's own install base, each guarded
//! by a sibling `<name>.lock` file that clients hold shared while running. A candidate is deleted
//! only if its age exceeds the maximum and an exclusive non-blocking lock on its lock file
//! succeeds. Leftover `*.deleted` directories from interrupted passes are removed too.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

static MAX_AGE: Mutex<Option<Duration>> = Mutex::new(None);

/// Records `--experimental_install_base_gc_max_age` of the latest command; zero disables the GC.
pub(crate) fn register_max_age(max_age: Duration) {
    if let Ok(mut g) = MAX_AGE.lock() {
        *g = (!max_age.is_zero()).then_some(max_age);
    }
}

/// The registered maximum age, or `None` when the GC is disabled.
pub(crate) fn max_age() -> Option<Duration> {
    MAX_AGE.lock().ok().and_then(|g| *g)
}

fn is_install_base_name(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Tries to take an exclusive non-blocking lock; the lock is released when the file is dropped.
#[cfg(unix)]
fn try_lock_exclusive(file: &File) -> bool {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
    }
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    // SAFETY: plain libc call on a valid descriptor.
    unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) == 0 }
}

#[cfg(not(unix))]
fn try_lock_exclusive(_file: &File) -> bool {
    false
}

fn mtime(p: &Path) -> Option<SystemTime> {
    fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Runs one pass for the install base `install_base`; returns the number of removed install bases.
pub(crate) fn collect(
    install_base: &Path,
    max_age: Duration,
    now: SystemTime,
    cancel: &AtomicBool,
) -> usize {
    let Some(parent) = install_base.parent() else {
        return 0;
    };
    let own = install_base.file_name().map(|n| n.to_os_string());
    let Ok(rd) = fs::read_dir(parent) else {
        return 0;
    };
    let mut removed = 0;
    for entry in rd.flatten() {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        if let Some(stem) = name_str.strip_suffix(".deleted") {
            if is_install_base_name(stem) {
                let _ = fs::remove_dir_all(&path);
            }
            continue;
        }
        if !is_install_base_name(name_str) || Some(&name) == own.as_ref() {
            continue;
        }
        if !path.is_dir() {
            continue;
        }
        let lock_path: PathBuf = parent.join(format!("{name_str}.lock"));
        let Ok(lock) = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
        else {
            continue;
        };
        if !try_lock_exclusive(&lock) {
            continue; // in use by a client
        }
        let last_use = [mtime(&path), mtime(&lock_path)]
            .into_iter()
            .flatten()
            .max();
        let idle = last_use
            .and_then(|t| now.duration_since(t).ok())
            .unwrap_or(Duration::ZERO);
        if idle < max_age {
            continue;
        }
        // Rename first so an interrupted deletion is recognizable (and resumed) as `*.deleted`.
        let doomed = parent.join(format!("{name_str}.deleted"));
        let target = if fs::rename(&path, &doomed).is_ok() {
            doomed
        } else {
            path
        };
        if fs::remove_dir_all(&target).is_ok() {
            let _ = fs::remove_file(&lock_path);
            removed += 1;
        }
    }
    removed
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const OLD: &str = "0123456789abcdef0123456789abcdef";
    const USED: &str = "fedcba9876543210fedcba9876543210";
    const OWN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const LEFTOVER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn collects_only_old_unlocked_foreign_install_bases() {
        let root = std::env::temp_dir().join(format!("zel-ibgc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for n in [OLD, USED, OWN] {
            fs::create_dir_all(root.join(n).join("sub")).unwrap();
            fs::write(root.join(n).join("sub/f"), b"x").unwrap();
        }
        fs::create_dir_all(root.join(format!("{LEFTOVER}.deleted"))).unwrap();
        fs::create_dir_all(root.join("not-an-install-base")).unwrap();
        let held = File::create(root.join(format!("{USED}.lock"))).unwrap();
        assert!(try_lock_exclusive(&held));

        let cancel = AtomicBool::new(false);
        let now = SystemTime::now() + Duration::from_secs(40 * 86400);
        let n = collect(
            &root.join(OWN),
            Duration::from_secs(30 * 86400),
            now,
            &cancel,
        );
        assert_eq!(n, 1);
        assert!(!root.join(OLD).exists());
        assert!(!root.join(format!("{OLD}.lock")).exists());
        assert!(root.join(USED).exists(), "locked by a client");
        assert!(root.join(OWN).exists(), "own install base");
        assert!(!root.join(format!("{LEFTOVER}.deleted")).exists());
        assert!(root.join("not-an-install-base").exists());

        // A recently used install base survives.
        fs::create_dir_all(root.join(OLD)).unwrap();
        let n = collect(
            &root.join(OWN),
            Duration::from_secs(30 * 86400),
            SystemTime::now(),
            &cancel,
        );
        assert_eq!(n, 0);
        assert!(root.join(OLD).exists());
        let _ = fs::remove_dir_all(&root);
    }
}
