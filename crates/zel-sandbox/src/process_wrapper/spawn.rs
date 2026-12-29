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

//! Launches the wrapped command with `posix_spawn` instead of `fork` + `pre_exec` + `exec`.
//!
//! `std::process::Command` falls back to `fork` as soon as a `pre_exec` hook is installed. The
//! daemon holds gigabytes of touched heap, so every `fork` copies that address space's page
//! tables, and concurrent forks serialize on the address-space lock. `posix_spawn` (a
//! `CLONE_VM | CLONE_VFORK` clone on glibc, a dedicated syscall on macOS) does not.
//!
//! The child set-up that the old hook did maps one to one onto spawn attributes:
//!
//! | old `pre_exec` step                | here                                              |
//! |------------------------------------|---------------------------------------------------|
//! | `signal(sig, SIG_DFL)` for all sigs | `POSIX_SPAWN_SETSIGDEF` with every settable signal |
//! | `sigprocmask(SIG_SETMASK, {})`     | `POSIX_SPAWN_SETSIGMASK` with the empty set       |
//! | `setsid()`                         | `POSIX_SPAWN_SETSID`                              |
//! | `Command::current_dir`             | `posix_spawn_file_actions_addchdir_np`            |
//! | `Command::stdin/stdout/stderr`     | `adddup2` / `addopen` file actions                |
//! | `umask(022)`                       | not expressible; see [`umask_is_022`]             |
//!
//! Anything the fast path cannot reproduce exactly (a bare program name that needs a `PATH`
//! search in the child's environment, a non-default umask, an `ENOEXEC` script without a
//! shebang) returns `Ok(None)` and the caller uses the `Command` path, which is unchanged.

use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io::PipeReader;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

/// What to connect to one of the child's output descriptors.
pub(super) enum Output<'a> {
    /// A fresh pipe whose read end is returned to the caller.
    Pipe,
    /// An already opened file (`-o` / `-e` redirect).
    File(&'a File),
}

pub(super) struct Spawned {
    pub pid: i32,
    pub stdout: Option<PipeReader>,
    pub stderr: Option<PipeReader>,
}

/// `POSIX_SPAWN_SETSID` is not in the `libc` crate for Apple targets (macOS 10.15+ value).
#[cfg(target_os = "macos")]
const POSIX_SPAWN_SETSID: libc::c_short = 0x0400;
#[cfg(not(target_os = "macos"))]
const POSIX_SPAWN_SETSID: libc::c_short = libc::POSIX_SPAWN_SETSID;

/// Whether the process umask is already `022`, the value the wrapper gives the child.
///
/// `posix_spawn` cannot set the child's umask, and changing the daemon's own umask would change
/// the permissions of files the daemon creates. `umask` can only be read by setting it, so the
/// mask is probed once per process with the same swap-and-restore `daemon_client` uses. The
/// daemon does not change its umask after start-up. When it is not `022` the caller keeps
/// the `fork` path, which sets it in the child.
fn umask_is_022() -> bool {
    static IS_022: OnceLock<bool> = OnceLock::new();
    *IS_022.get_or_init(|| {
        // SAFETY: `umask` takes and returns plain integers; the second call restores the mask.
        unsafe {
            let m = libc::umask(0o022);
            libc::umask(m);
            m & 0o777 == 0o022
        }
    })
}

fn cstring(s: &OsStr) -> std::io::Result<CString> {
    CString::new(s.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "nul byte found in provided data",
        )
    })
}

fn check(rc: libc::c_int) -> std::io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(rc))
    }
}

/// Owns an initialized `posix_spawnattr_t` and destroys it on drop.
struct Attr(libc::posix_spawnattr_t);

impl Attr {
    fn new() -> std::io::Result<Self> {
        let mut a = std::mem::MaybeUninit::uninit();
        // SAFETY: `a` is valid for writes; `init` fully initializes it on success.
        check(unsafe { libc::posix_spawnattr_init(a.as_mut_ptr()) })?;
        Ok(Self(unsafe { a.assume_init() }))
    }
}

impl Drop for Attr {
    fn drop(&mut self) {
        // SAFETY: initialized in `new`.
        unsafe { libc::posix_spawnattr_destroy(&mut self.0) };
    }
}

/// Owns an initialized `posix_spawn_file_actions_t` and destroys it on drop.
struct Actions(libc::posix_spawn_file_actions_t);

impl Actions {
    fn new() -> std::io::Result<Self> {
        let mut a = std::mem::MaybeUninit::uninit();
        // SAFETY: as for `Attr::new`.
        check(unsafe { libc::posix_spawn_file_actions_init(a.as_mut_ptr()) })?;
        Ok(Self(unsafe { a.assume_init() }))
    }

    fn dup2(&mut self, from: i32, to: i32) -> std::io::Result<()> {
        // SAFETY: initialized in `new`.
        check(unsafe { libc::posix_spawn_file_actions_adddup2(&mut self.0, from, to) })
    }
}

impl Drop for Actions {
    fn drop(&mut self) {
        // SAFETY: initialized in `new`.
        unsafe { libc::posix_spawn_file_actions_destroy(&mut self.0) };
    }
}

/// The signals whose disposition the old hook reset: all but `SIGKILL`/`SIGSTOP` (cannot be
/// changed) and, on Linux, the two NPTL-internal real-time signals.
fn default_signal_set() -> std::io::Result<libc::sigset_t> {
    #[cfg(target_os = "macos")]
    const MAX_SIG: i32 = 31;
    #[cfg(not(target_os = "macos"))]
    const MAX_SIG: i32 = 64;
    let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: `set` is valid for writes and initialized by `sigemptyset`.
    unsafe {
        if libc::sigemptyset(set.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut set = set.assume_init();
        for sig in 1..=MAX_SIG {
            if sig == libc::SIGKILL || sig == libc::SIGSTOP {
                continue;
            }
            #[cfg(target_os = "linux")]
            if sig == 32 || sig == 33 {
                continue;
            }
            libc::sigaddset(&mut set, sig);
        }
        Ok(set)
    }
}

/// Spawns `args` in a new session. Returns `Ok(None)` when the caller must use the `Command`
/// path instead (nothing has been started and `stdout`/`stderr` files are untouched).
///
/// `env`: when `Some`, the child's environment is exactly this map; otherwise the daemon's.
/// `stdin_null`: connect `/dev/null` to fd 0 instead of inheriting it.
pub(super) fn spawn_session_leader(
    args: &[String],
    env: Option<&std::collections::BTreeMap<String, String>>,
    cwd: Option<&str>,
    stdin_null: bool,
    stdout: Output<'_>,
    stderr: Output<'_>,
) -> std::io::Result<Option<Spawned>> {
    let Some(program) = args.first() else {
        return Ok(None);
    };
    // A bare name needs a PATH search using the child's PATH; `Command` does that.
    if !program.contains('/') || !umask_is_022() {
        return Ok(None);
    }

    let argv: Vec<CString> = args
        .iter()
        .map(|a| cstring(OsStr::new(a)))
        .collect::<std::io::Result<_>>()?;
    let envp: Vec<CString> = match env {
        Some(map) => map
            .iter()
            .map(|(k, v)| {
                let mut kv = k.clone().into_bytes();
                kv.push(b'=');
                kv.extend_from_slice(v.as_bytes());
                cstring(OsStr::from_bytes(&kv))
            })
            .collect::<std::io::Result<_>>()?,
        None => std::env::vars_os()
            .map(|(k, v)| {
                let mut kv = k.as_bytes().to_vec();
                kv.push(b'=');
                kv.extend_from_slice(v.as_bytes());
                cstring(OsStr::from_bytes(&kv))
            })
            .collect::<std::io::Result<_>>()?,
    };
    // A relative program path is resolved against the child's cwd after the chdir file action.
    // macOS has a bug where `posix_spawn` with `addchdir_np` and a relative program path starts
    // the program but returns `ENOENT`, so hand it an absolute path (the same file, since the
    // cwd is made absolute here too). `argv[0]` keeps the original spelling.
    let exe = match cwd {
        Some(c) if !Path::new(program).is_absolute() => {
            cstring(std::path::absolute(c)?.join(program).as_os_str())?
        }
        _ => cstring(OsStr::new(program))?,
    };
    // `chdir` + a short relative path can work where the joined absolute path is too long.
    if exe.as_bytes().len() >= libc::PATH_MAX as usize {
        return Ok(None);
    }
    let cwd = cwd
        .map(|c| cstring(std::path::absolute(c)?.as_os_str()))
        .transpose()?;
    let null_path = cstring(OsStr::new("/dev/null"))?;

    let mut argv_ptrs: Vec<*mut libc::c_char> = argv.iter().map(|a| a.as_ptr() as *mut _).collect();
    argv_ptrs.push(std::ptr::null_mut());
    let mut envp_ptrs: Vec<*mut libc::c_char> = envp.iter().map(|a| a.as_ptr() as *mut _).collect();
    envp_ptrs.push(std::ptr::null_mut());

    // Pipes are created with `O_CLOEXEC`; `dup2` onto 1/2 clears it on the copies only.
    // Source descriptors must not be 0, 1 or 2 (possible when the daemon was started with a
    // standard stream closed): `addopen` onto 0 or an earlier `dup2` could close them before
    // they are duplicated, and `dup2(fd, fd)` keeps `FD_CLOEXEC`. Move such fds to >= 3 first.
    let mut child_ends: Vec<OwnedFd> = Vec::new();
    let mut open_output = |out: Output<'_>| -> std::io::Result<(i32, Option<PipeReader>)> {
        let (fd, read): (OwnedFd, Option<PipeReader>) = match out {
            Output::Pipe => {
                let (r, w) = std::io::pipe()?;
                (w.into(), Some(r))
            }
            Output::File(f) => (f.try_clone()?.into(), None),
        };
        let fd = if fd.as_raw_fd() < 3 {
            // SAFETY: `F_DUPFD_CLOEXEC` returns a new fd >= 3 or -1.
            let n = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
            if n < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `n` is a fresh descriptor owned by nothing else.
            unsafe { std::os::fd::FromRawFd::from_raw_fd(n) }
        } else {
            fd
        };
        let raw = fd.as_raw_fd();
        child_ends.push(fd);
        Ok((raw, read))
    };
    let (out_fd, out_read) = open_output(stdout)?;
    let (err_fd, err_read) = open_output(stderr)?;

    let mut attr = Attr::new()?;
    let mut actions = Actions::new()?;
    let defaults = default_signal_set()?;
    // SAFETY: `empty` is initialized by `sigemptyset` before use.
    let empty = unsafe {
        let mut e = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        libc::sigemptyset(e.as_mut_ptr());
        e.assume_init()
    };
    // SAFETY: `attr` is initialized and the sets live for the call.
    unsafe {
        check(libc::posix_spawnattr_setsigdefault(&mut attr.0, &defaults))?;
        check(libc::posix_spawnattr_setsigmask(&mut attr.0, &empty))?;
        check(libc::posix_spawnattr_setflags(
            &mut attr.0,
            POSIX_SPAWN_SETSID
                | libc::POSIX_SPAWN_SETSIGDEF as libc::c_short
                | libc::POSIX_SPAWN_SETSIGMASK as libc::c_short,
        ))?;
        if let Some(cwd) = &cwd {
            check(libc::posix_spawn_file_actions_addchdir_np(
                &mut actions.0,
                cwd.as_ptr(),
            ))?;
        }
        if stdin_null {
            check(libc::posix_spawn_file_actions_addopen(
                &mut actions.0,
                0,
                null_path.as_ptr(),
                libc::O_RDONLY,
                0,
            ))?;
        }
    }
    actions.dup2(out_fd, 1)?;
    actions.dup2(err_fd, 2)?;

    let mut pid: libc::pid_t = 0;
    // SAFETY: all pointers are valid NUL-terminated arrays kept alive until the call returns.
    let rc = unsafe {
        libc::posix_spawn(
            &mut pid,
            exe.as_ptr(),
            &actions.0,
            &attr.0,
            argv_ptrs.as_ptr(),
            envp_ptrs.as_ptr(),
        )
    };
    drop(child_ends);
    match rc {
        0 => Ok(Some(Spawned {
            pid,
            stdout: out_read,
            stderr: err_read,
        })),
        // `execvp` runs scripts without a shebang through `sh`; keep that behaviour.
        libc::ENOEXEC => Ok(None),
        rc => Err(std::io::Error::from_raw_os_error(rc)),
    }
}
