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

//! `posix_spawn` launcher for repository-rule `execute`.
//!
//! `Command::pre_exec(setsid)` makes std `fork`, which copies the daemon's page tables for every
//! `ctx.execute` (42-45 ms instead of 5-7 ms at 1 GiB RSS on Linux). `POSIX_SPAWN_SETSID` gives the
//! same session without the fork. What the old path did is kept: new session, the signal mask
//! cleared and `SIGPIPE` back to default (std's own child set-up), cwd, exact environment,
//! `/dev/null` stdin, piped stdout/stderr. Program lookup follows `execvp` with the child's
//! `PATH`, trying each entry like `execvp`. Anything this cannot reproduce (nothing found on
//! `PATH`, `ENOEXEC`) returns `Ok(None)`
//! and the caller uses `Command` unchanged.

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::io::PipeReader;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub(crate) struct Spawned {
    pub pid: i32,
    pub stdout: PipeReader,
    pub stderr: PipeReader,
}

/// `POSIX_SPAWN_SETSID` is missing from the `libc` crate on Apple targets (macOS 10.15+ value).
#[cfg(target_os = "macos")]
const POSIX_SPAWN_SETSID: libc::c_short = 0x0400;
#[cfg(not(target_os = "macos"))]
const POSIX_SPAWN_SETSID: libc::c_short = libc::POSIX_SPAWN_SETSID;

/// `execvp`'s fallback when the environment has no `PATH` (`_PATH_DEFPATH` / `confstr`).
#[cfg(target_os = "macos")]
const DEFAULT_PATH: &str = "/usr/bin:/bin";
#[cfg(not(target_os = "macos"))]
const DEFAULT_PATH: &str = "/bin:/usr/bin";

fn cstring(bytes: &[u8]) -> std::io::Result<CString> {
    CString::new(bytes).map_err(|_| {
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

/// Every file `execvp(program)` would try, in order. `execvp` keeps going after `EACCES` and a
/// few other errors, so the caller tries each candidate until one starts. An empty result means
/// "use `Command`".
fn program_candidates(program: &str, env: &BTreeMap<String, String>) -> Vec<PathBuf> {
    if program.contains('/') {
        // A path with a directory part is resolved against the child's working directory after
        // the chdir. It is passed as written (a shebang script sees it as its `$0`), except on
        // macOS, where `posix_spawn` with `addchdir_np` and a relative path starts the program
        // but returns `ENOENT`: there the `Command` path handles it.
        if cfg!(target_os = "macos") && !Path::new(program).is_absolute() {
            return Vec::new();
        }
        return vec![PathBuf::from(program)];
    }
    let path = env.get("PATH").map_or(DEFAULT_PATH, String::as_str);
    // `execvp` hands the kernel `dir/program` as written, so a relative (or empty) `PATH` entry
    // would be seen by a script as a relative `$0`; leave those to `Command`.
    if path.split(':').any(|dir| !Path::new(dir).is_absolute()) {
        return Vec::new();
    }
    path.split(':')
        .map(|dir| Path::new(dir).join(program))
        .filter(|cand| std::fs::symlink_metadata(cand).is_ok())
        .collect()
}

/// Errors after which `execvp` tries the next `PATH` entry.
fn execvp_continues(errno: i32) -> bool {
    matches!(
        errno,
        libc::EACCES
            | libc::ENOENT
            | libc::ENOTDIR
            | libc::ELOOP
            | libc::ESTALE
            | libc::ENODEV
            | libc::ETIMEDOUT
    )
}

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

struct Actions(libc::posix_spawn_file_actions_t);

impl Actions {
    fn new() -> std::io::Result<Self> {
        let mut a = std::mem::MaybeUninit::uninit();
        // SAFETY: as for `Attr::new`.
        check(unsafe { libc::posix_spawn_file_actions_init(a.as_mut_ptr()) })?;
        Ok(Self(unsafe { a.assume_init() }))
    }
}

impl Drop for Actions {
    fn drop(&mut self) {
        // SAFETY: initialized in `new`.
        unsafe { libc::posix_spawn_file_actions_destroy(&mut self.0) };
    }
}

/// A pipe whose write end is not 0, 1 or 2, so file actions cannot clobber it.
fn pipe_clear_of_stdio() -> std::io::Result<(PipeReader, OwnedFd)> {
    let (r, w) = std::io::pipe()?;
    let w: OwnedFd = w.into();
    if w.as_raw_fd() >= 3 {
        return Ok((r, w));
    }
    // SAFETY: `F_DUPFD_CLOEXEC` returns a new fd >= 3 or -1.
    let n = unsafe { libc::fcntl(w.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `n` is a fresh descriptor nothing else owns.
    Ok((r, unsafe { OwnedFd::from_raw_fd(n) }))
}

/// Spawns `argv` in `wd` with exactly `env`, in a new session, stdin from `/dev/null` and
/// stdout/stderr piped. `Ok(None)`: use the `Command` path instead (nothing was started).
/// The signal mask is cleared, which is what std's `Command` does in the child as well.
pub(crate) fn spawn_in_new_session(
    argv: &[String],
    wd: &Path,
    env: &BTreeMap<String, String>,
) -> std::io::Result<Option<Spawned>> {
    let Some(program) = argv.first() else {
        return Ok(None);
    };
    let candidates = program_candidates(program, env);
    if candidates.is_empty() {
        return Ok(None);
    }
    let candidates: Vec<CString> = candidates
        .iter()
        .map(|c| cstring(c.as_os_str().as_bytes()))
        .collect::<std::io::Result<_>>()?;
    let args: Vec<CString> = argv
        .iter()
        .map(|a| cstring(a.as_bytes()))
        .collect::<std::io::Result<_>>()?;
    let envp: Vec<CString> = env
        .iter()
        .map(|(k, v)| cstring(format!("{k}={v}").as_bytes()))
        .collect::<std::io::Result<_>>()?;
    let wd = cstring(wd.as_os_str().as_bytes())?;
    let null = cstring(OsStr::new("/dev/null").as_bytes())?;
    let mut argv_ptrs: Vec<*mut libc::c_char> = args.iter().map(|a| a.as_ptr() as *mut _).collect();
    argv_ptrs.push(std::ptr::null_mut());
    let mut envp_ptrs: Vec<*mut libc::c_char> = envp.iter().map(|a| a.as_ptr() as *mut _).collect();
    envp_ptrs.push(std::ptr::null_mut());

    let (out_r, out_w) = pipe_clear_of_stdio()?;
    let (err_r, err_w) = pipe_clear_of_stdio()?;

    let mut attr = Attr::new()?;
    let mut actions = Actions::new()?;
    // SAFETY: the sets are initialized by `sigemptyset`/`sigaddset` before use, and `attr` and
    // `actions` are initialized.
    unsafe {
        let mut empty = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        libc::sigemptyset(empty.as_mut_ptr());
        let empty = empty.assume_init();
        let mut pipe_sig = empty;
        libc::sigaddset(&mut pipe_sig, libc::SIGPIPE);
        check(libc::posix_spawnattr_setsigmask(&mut attr.0, &empty))?;
        check(libc::posix_spawnattr_setsigdefault(&mut attr.0, &pipe_sig))?;
        check(libc::posix_spawnattr_setflags(
            &mut attr.0,
            POSIX_SPAWN_SETSID
                | libc::POSIX_SPAWN_SETSIGMASK as libc::c_short
                | libc::POSIX_SPAWN_SETSIGDEF as libc::c_short,
        ))?;
        check(libc::posix_spawn_file_actions_addchdir_np(
            &mut actions.0,
            wd.as_ptr(),
        ))?;
        check(libc::posix_spawn_file_actions_addopen(
            &mut actions.0,
            0,
            null.as_ptr(),
            libc::O_RDONLY,
            0,
        ))?;
        check(libc::posix_spawn_file_actions_adddup2(
            &mut actions.0,
            out_w.as_raw_fd(),
            1,
        ))?;
        check(libc::posix_spawn_file_actions_adddup2(
            &mut actions.0,
            err_w.as_raw_fd(),
            2,
        ))?;
    }

    let mut last_err = None;
    for exe in &candidates {
        let mut pid: libc::pid_t = 0;
        // SAFETY: every pointer is a valid NUL-terminated array that outlives the call.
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
        match rc {
            0 => {
                drop((out_w, err_w));
                return Ok(Some(Spawned {
                    pid,
                    stdout: out_r,
                    stderr: err_r,
                }));
            }
            // `execvp` runs a script without a shebang through `sh`; `Command` keeps doing that.
            libc::ENOEXEC => return Ok(None),
            rc if execvp_continues(rc) => last_err = Some(rc),
            rc => return Err(std::io::Error::from_raw_os_error(rc)),
        }
    }
    // Every candidate failed with an error `execvp` would report as its last.
    Err(std::io::Error::from_raw_os_error(
        last_err.unwrap_or(libc::ENOENT),
    ))
}

/// Non-blocking `waitpid`: `Some(status)` once the child exited.
pub(crate) fn try_wait(pid: i32) -> std::io::Result<Option<std::process::ExitStatus>> {
    use std::os::unix::process::ExitStatusExt;
    loop {
        let mut status = 0;
        // SAFETY: `status` is a valid out pointer.
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if r == pid {
            return Ok(Some(std::process::ExitStatus::from_raw(status)));
        }
        if r == 0 {
            return Ok(None);
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// `SIGKILL` to the child (not its group, like `Child::kill`), then reap it.
pub(crate) fn kill_and_reap(pid: i32) {
    // SAFETY: plain kill(2)/waitpid(2) on a child this process spawned.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        let mut status = 0;
        while libc::waitpid(pid, &mut status, 0) < 0
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {}
    }
}
