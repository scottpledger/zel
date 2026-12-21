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

/// `--experimental_install_base_gc_max_age` default (30 days) until a command registers its value.
static MAX_AGE: Mutex<Option<Duration>> = Mutex::new(Some(Duration::from_secs(30 * 86400)));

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

/// Tries to take an exclusive non-blocking lock the way the client's install base lock does
/// (`fcntl` on Linux in addition to `flock`, `LockFileEx` at byte 4096 on Windows); the lock is
/// released when the file is dropped.
#[cfg(unix)]
fn try_lock_exclusive(file: &File) -> bool {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
        #[cfg(not(target_os = "macos"))]
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    let fd = file.as_raw_fd();
    // Clients on Linux also take an fcntl lock, which does not conflict with flock.
    #[cfg(not(target_os = "macos"))]
    {
        #[repr(C)]
        struct PosixFlock {
            l_type: i16,
            l_whence: i16,
            l_start: i64,
            l_len: i64,
            l_pid: i32,
        }
        const F_SETLK: i32 = 6;
        const F_WRLCK: i16 = 1;
        let mut fl = PosixFlock {
            l_type: F_WRLCK,
            l_whence: 0,
            l_start: 0,
            l_len: 1,
            l_pid: 0,
        };
        #[cfg(target_os = "linux")]
        // SAFETY: `fl` is a valid `struct flock` for the lifetime of the call.
        let mut rc = unsafe {
            fcntl(fd, 37 /* F_OFD_SETLK */, &mut fl as *mut PosixFlock)
        };
        #[cfg(target_os = "linux")]
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(22) {
            // SAFETY: as above.
            rc = unsafe { fcntl(fd, F_SETLK, &mut fl as *mut PosixFlock) };
        }
        #[cfg(not(target_os = "linux"))]
        // SAFETY: as above.
        let rc = unsafe { fcntl(fd, F_SETLK, &mut fl as *mut PosixFlock) };
        if rc != 0 {
            return false;
        }
    }
    // SAFETY: plain libc call on a valid descriptor.
    unsafe { flock(fd, LOCK_EX | LOCK_NB) == 0 }
}

#[cfg(windows)]
fn try_lock_exclusive(file: &File) -> bool {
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
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 1;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 2;
    let mut ov = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 4096,
        offset_high: 0,
        event: std::ptr::null_mut(),
    };
    // SAFETY: valid handle and overlapped structure for the duration of the call.
    unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_FAIL_IMMEDIATELY | LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut ov,
        ) != 0
    }
}

#[cfg(not(any(unix, windows)))]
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
    let own = install_base.file_name().map(std::ffi::OsStr::to_os_string);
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
        // A lock file created just now says nothing about when the install base was last used.
        let lock_mtime = mtime(&lock_path);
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
        let last_use = [mtime(&path), lock_mtime].into_iter().flatten().max();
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
        assert!(max_age().is_some(), "enabled by default");
        let _ = fs::remove_dir_all(&root);
    }
}
