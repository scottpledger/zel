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

//! Native POSIX and Windows process, signal, rlimit, and OS inspection helpers
//! shared by the client and the daemon (zero external crates).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

pub const SIGHUP: i32 = 1;
pub const SIGINT: i32 = 2;
pub const SIGQUIT: i32 = 3;
pub const SIGKILL: i32 = 9;
pub const SIGPIPE: i32 = 13;
pub const SIGTERM: i32 = 15;
pub const SIGWINCH: i32 = 28;

/// Last signal delivered to a handler installed with [`install_handler`] (0 = none).
pub static LAST_SIGNAL: AtomicI32 = AtomicI32::new(0);
/// Total number of signals delivered to handlers installed with [`install_handler`].
pub static SIGNAL_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Number of `SIGINT` signals delivered.
pub static SIGINT_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Number of `SIGTERM` signals delivered.
pub static SIGTERM_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Number of `SIGQUIT` signals delivered.
pub static SIGQUIT_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Number of `SIGWINCH` signals delivered.
pub static SIGWINCH_COUNT: AtomicUsize = AtomicUsize::new(0);

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
    fn killpg(pgrp: i32, sig: i32) -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn signal(sig: i32, handler: usize) -> usize;
    fn sysv_signal(sig: i32, handler: usize) -> usize;
    fn setsid() -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn open(path: *const std::os::raw::c_char, oflag: i32, ...) -> i32;
    fn dup2(oldfd: i32, newfd: i32) -> i32;
    fn close(fd: i32) -> i32;
    fn sigemptyset(set: *mut SigSet) -> i32;
    fn sigaddset(set: *mut SigSet, signum: i32) -> i32;
    fn sigprocmask(how: i32, set: *const SigSet, oldset: *mut SigSet) -> i32;
    fn geteuid() -> u32;
    fn getpwuid(uid: u32) -> *const Passwd;
}

#[cfg(unix)]
#[repr(C)]
struct SigSet {
    bits: [u64; 16],
}

#[cfg(all(unix, target_os = "linux"))]
#[repr(C)]
struct Passwd {
    pw_name: *const std::os::raw::c_char,
    pw_passwd: *const std::os::raw::c_char,
    pw_uid: u32,
    pw_gid: u32,
    pw_gecos: *const std::os::raw::c_char,
    pw_dir: *const std::os::raw::c_char,
    pw_shell: *const std::os::raw::c_char,
}

#[cfg(all(unix, target_os = "macos"))]
#[repr(C)]
struct Passwd {
    pw_name: *const std::os::raw::c_char,
    pw_passwd: *const std::os::raw::c_char,
    pw_uid: u32,
    pw_gid: u32,
    pw_change: isize,
    pw_class: *const std::os::raw::c_char,
    pw_gecos: *const std::os::raw::c_char,
    pw_dir: *const std::os::raw::c_char,
    pw_shell: *const std::os::raw::c_char,
    pw_expire: isize,
    pw_fields: i32,
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
#[repr(C)]
struct Passwd {
    pw_name: *const std::os::raw::c_char,
    pw_passwd: *const std::os::raw::c_char,
    pw_uid: u32,
    pw_gid: u32,
    pw_dir: *const std::os::raw::c_char,
}

fn record_signal(sig: i32) {
    LAST_SIGNAL.store(sig, Ordering::SeqCst);
    match sig {
        SIGINT => {
            SIGINT_COUNT.fetch_add(1, Ordering::SeqCst);
            SIGNAL_COUNT.fetch_add(1, Ordering::SeqCst);
        }
        SIGTERM => {
            SIGTERM_COUNT.fetch_add(1, Ordering::SeqCst);
            SIGNAL_COUNT.fetch_add(1, Ordering::SeqCst);
        }
        SIGQUIT => {
            SIGQUIT_COUNT.fetch_add(1, Ordering::SeqCst);
        }
        SIGWINCH => {
            SIGWINCH_COUNT.fetch_add(1, Ordering::SeqCst);
        }
        _ => {
            SIGNAL_COUNT.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[cfg(unix)]
extern "C" fn on_signal(sig: i32) {
    #[cfg(target_os = "linux")]
    // SAFETY: `signal` only takes a signal number and a handler address; re-installing our own handler is always sound.
    unsafe {
        let _ = signal(sig, on_signal as *const () as usize);
    }
    record_signal(sig);
}

#[cfg(windows)]
extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
    match ctrl_type {
        // CTRL_C_EVENT
        0 => {
            record_signal(SIGINT);
            1
        }
        // CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT
        1 | 2 | 6 => {
            record_signal(SIGTERM);
            1
        }
        _ => 0,
    }
}

/// Unblocks `SIGINT`, `SIGTERM`, `SIGQUIT`, `SIGPIPE`, and `SIGWINCH` in the current thread's signal mask.
pub fn unblock_client_signals() {
    #[cfg(unix)]
    // SAFETY: Raw libc calls on a stack-local, fully initialized signal set; no pointers escape.
    unsafe {
        #[cfg(target_os = "macos")]
        const SIG_UNBLOCK: i32 = 2;
        #[cfg(not(target_os = "macos"))]
        const SIG_UNBLOCK: i32 = 1;
        let mut set: SigSet = std::mem::zeroed();
        sigemptyset(&mut set);
        for s in [SIGINT, SIGTERM, SIGQUIT, SIGPIPE, SIGWINCH] {
            sigaddset(&mut set, s);
        }
        sigprocmask(SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

/// Installs a handler for `sig` that records it in [`LAST_SIGNAL`] and the per-signal counters.
pub fn install_handler(sig: i32) {
    #[cfg(unix)]
    // SAFETY: `on_signal` is an `extern "C" fn(i32)` matching the handler ABI that `signal` expects.
    unsafe {
        let _ = sysv_signal;
        signal(sig, on_signal as *const () as usize);
    }
    #[cfg(windows)]
    {
        static INSTALLED: std::sync::Once = std::sync::Once::new();
        let _ = sig;
        INSTALLED.call_once(|| unsafe {
            let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
        });
    }
    #[cfg(all(not(unix), not(windows)))]
    let _ = sig;
}

/// Restores default disposition (`SIG_DFL`) for `sig`.
pub fn restore_default_signal(sig: i32) {
    #[cfg(unix)]
    // SAFETY: `signal(sig, SIG_DFL)` takes no pointers and is sound for any signal number.
    unsafe {
        signal(sig, 0);
    }
    #[cfg(not(unix))]
    let _ = sig;
}

/// Ignores `sig` in this process.
pub fn ignore_signal(sig: i32) {
    #[cfg(unix)]
    // SAFETY: `signal(sig, SIG_IGN)` takes no pointers and is sound for any signal number.
    unsafe {
        signal(sig, 1);
    }
    #[cfg(not(unix))]
    let _ = sig;
}

/// Detaches a child process into a new session (`setsid`) and ignores `SIGHUP` (`daemonize.cc`).
///
/// # Safety
/// Async-signal-safe; intended for `CommandExt::pre_exec` in a forked child before `exec`.
#[cfg(unix)]
pub unsafe fn setsid_and_ignore_sighup() {
    unsafe {
        let _ = setsid();
        let _ = signal(SIGHUP, 1);
    }
}

/// Ensures file descriptors 0, 1, and 2 are open by binding closed ones to `/dev/null` (`SetupStdStreams`).
pub fn setup_std_streams() {
    #[cfg(unix)]
    // SAFETY: Plain fd syscalls (`fcntl`/`open`/`dup2`/`close`) on descriptors 0-2; pointers passed are NUL-terminated literals.
    unsafe {
        const F_GETFD: i32 = 1;
        const O_RDONLY: i32 = 0;
        const O_WRONLY: i32 = 1;
        let devnull = b"/dev/null\0";
        for fd in 0..=2 {
            if fcntl(fd, F_GETFD) == -1 {
                let flags = if fd == 0 { O_RDONLY } else { O_WRONLY };
                let opened = open(devnull.as_ptr() as *const std::os::raw::c_char, flags);
                if opened >= 0 && opened != fd {
                    let _ = dup2(opened, fd);
                    let _ = close(opened);
                }
            }
        }
    }
}

/// User name from `getpwuid(geteuid())` on Unix, the fallback Bazel's `GetUserName` uses when
/// `USER` is unset.
pub fn passwd_user_name() -> Option<String> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    // SAFETY: `getpwuid` returns null or a pointer to libc-owned static storage; both are null-checked before dereferencing and the string is copied out immediately.
    unsafe {
        let pw = getpwuid(geteuid());
        if pw.is_null() || (*pw).pw_name.is_null() {
            return None;
        }
        let s = std::ffi::CStr::from_ptr((*pw).pw_name)
            .to_string_lossy()
            .into_owned();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Home directory fallback via `getpwuid(geteuid())` on Unix when `HOME` is unset.
pub fn passwd_home_dir() -> Option<String> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    // SAFETY: `getpwuid` returns null or a pointer to libc-owned static storage; both are null-checked before dereferencing and the string is copied out immediately.
    unsafe {
        let pw = getpwuid(geteuid());
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        let s = std::ffi::CStr::from_ptr((*pw).pw_dir)
            .to_string_lossy()
            .into_owned();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(
        desired_access: u32,
        inherit_handle: i32,
        process_id: u32,
    ) -> *mut core::ffi::c_void;
    fn GetExitCodeProcess(process: *mut core::ffi::c_void, exit_code: *mut u32) -> i32;
    fn TerminateProcess(process: *mut core::ffi::c_void, exit_code: u32) -> i32;
    fn CloseHandle(object: *mut core::ffi::c_void) -> i32;
    fn SetConsoleCtrlHandler(
        handler_routine: Option<extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
}

/// True if a process with `pid` exists and has not terminated (reaps an exited direct child first
/// so a leaked daemon `Child` never stays `<defunct>` and stalls `wait_for_exit`).
pub fn process_alive(pid: i32) -> bool {
    #[cfg(unix)]
    {
        if pid <= 0 {
            return false;
        }
        const WNOHANG: i32 = 1;
        let mut status: i32 = 0;
        // SAFETY: `waitpid` writes only to the live local `status`; a pid we do not own just fails with ECHILD.
        if unsafe { waitpid(pid, &mut status, WNOHANG) } == pid {
            return false;
        }
        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some(rparen) = stat.rfind(')') {
                if let Some(state) = stat.get(rparen + 2..).and_then(|rest| rest.chars().next()) {
                    if matches!(state, 'Z' | 'X') {
                        return false;
                    }
                }
            }
        }
        // SAFETY: `kill(pid, 0)` only probes for existence and sends no signal.
        let rc = unsafe { kill(pid, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1)
    }
    #[cfg(windows)]
    {
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        if pid <= 0 {
            return false;
        }
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
            if h.is_null() {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(h, &mut code);
            CloseHandle(h);
            ok != 0 && code == STILL_ACTIVE
        }
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = pid;
        false
    }
}

/// Sends `sig` to `pid`; returns whether the call succeeded.
pub fn send_signal(pid: i32, sig: i32) -> bool {
    #[cfg(unix)]
    {
        if pid <= 0 {
            return false;
        }
        // SAFETY: `kill` takes plain integers and no pointers.
        unsafe { kill(pid, sig) == 0 }
    }
    #[cfg(windows)]
    {
        const PROCESS_TERMINATE: u32 = 0x0001;
        if pid <= 0 || (sig != SIGKILL && sig != SIGTERM) {
            return false;
        }
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid as u32);
            if h.is_null() {
                return false;
            }
            let ok = TerminateProcess(h, 1);
            CloseHandle(h);
            ok != 0
        }
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = (pid, sig);
        false
    }
}

/// Sends `sig` to the process group `pgid` on Unix (and `pid` fallback on Windows).
pub fn send_process_group_signal(pgid: i32, sig: i32) -> bool {
    #[cfg(unix)]
    {
        if pgid <= 0 {
            return false;
        }
        // SAFETY: `killpg` takes plain integers and no pointers.
        let grp_ok = unsafe { killpg(pgid, sig) == 0 };
        // SAFETY: `kill` takes plain integers and no pointers.
        let pid_ok = unsafe { kill(pgid, sig) == 0 };
        grp_ok || pid_ok
    }
    #[cfg(not(unix))]
    {
        send_signal(pgid, sig)
    }
}

/// Returns the current working directory of `pid` (`GetProcessCWD` in `blaze_util_linux.cc` / `blaze_util_darwin.cc`).
pub fn get_process_cwd(pid: i32) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn proc_pidinfo(
                pid: i32,
                flavor: i32,
                arg: u64,
                buffer: *mut std::ffi::c_void,
                buffersize: i32,
            ) -> i32;
        }
        const PROC_PIDVNODEPATHINFO: i32 = 9;
        // `struct proc_vnodepathinfo` on 64-bit Darwin is 2352 bytes:
        // `pvi_cdir` (`vnode_info_path`: 152-byte `vnode_info` + 1024-byte `vip_path`) + `pvi_rdir` (1176 bytes).
        #[repr(C)]
        struct VnodeInfoPath {
            vip_vi: [u8; 152],
            vip_path: [u8; 1024],
        }
        #[repr(C)]
        struct ProcVnodePathInfo {
            pvi_cdir: VnodeInfoPath,
            pvi_rdir: VnodeInfoPath,
        }
        unsafe {
            let mut info: ProcVnodePathInfo = std::mem::zeroed();
            let sz = std::mem::size_of::<ProcVnodePathInfo>() as i32;
            let rc = proc_pidinfo(
                pid,
                PROC_PIDVNODEPATHINFO,
                0,
                &mut info as *mut ProcVnodePathInfo as *mut std::ffi::c_void,
                sz,
            );
            if rc == sz {
                let nul = info
                    .pvi_cdir
                    .vip_path
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(info.pvi_cdir.vip_path.len());
                if nul > 0 {
                    let s = String::from_utf8_lossy(&info.pvi_cdir.vip_path[..nul]).into_owned();
                    return Some(PathBuf::from(s));
                }
            }
        }
        None
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Queries `_CS_DARWIN_USER_TEMP_DIR` and `_CS_DARWIN_USER_CACHE_DIR` via `confstr(3)` on macOS.
pub fn darwin_user_dirs() -> (Option<String>, Option<String>) {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn confstr(name: i32, buf: *mut std::os::raw::c_char, len: usize) -> usize;
        }
        const CS_DARWIN_USER_TEMP_DIR: i32 = 65537;
        const CS_DARWIN_USER_CACHE_DIR: i32 = 65538;
        fn get_one(name: i32) -> Option<String> {
            let mut buf = vec![0u8; 1024];
            let n = unsafe { confstr(name, buf.as_mut_ptr() as *mut _, buf.len()) };
            if n == 0 || n > buf.len() {
                return None;
            }
            let end = buf.iter().position(|&b| b == 0).unwrap_or(n);
            let s = String::from_utf8_lossy(&buf[..end]).into_owned();
            (!s.is_empty()).then_some(s)
        }
        (
            get_one(CS_DARWIN_USER_TEMP_DIR),
            get_one(CS_DARWIN_USER_CACHE_DIR),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        (None, None)
    }
}

#[cfg(unix)]
extern "C" {
    fn ioctl(fd: i32, req: u64, ...) -> i32;
}

/// True if `fd` refers to a terminal.
pub fn is_tty(fd: i32) -> bool {
    zel_util::terminal::isatty(fd)
}

/// `blaze_util::IsStandardTerminal`: stdout and stderr are terminals, `TERM` is set and not one
/// of the terminals without color support, and Emacs sessions only count with `eterm-color`.
pub fn is_standard_terminal() -> bool {
    if !is_tty(1) || !is_tty(2) {
        return false;
    }
    let term = std::env::var("TERM").unwrap_or_default();
    standard_terminal_env(
        &term,
        std::env::var("EMACS").ok().as_deref() == Some("t")
            || std::env::var_os("INSIDE_EMACS").is_some(),
    )
}

fn standard_terminal_env(term: &str, in_emacs: bool) -> bool {
    if term.is_empty()
        || matches!(
            term,
            "dumb" | "emacs" | "xterm-mono" | "symbolics" | "9term"
        )
    {
        return false;
    }
    !in_emacs || term == "eterm-color"
}

/// Terminal `(columns, rows)` of `fd` (`TIOCGWINSZ`), falling back to `$COLUMNS`/`$LINES`, then `(80, 24)`.
pub fn terminal_size(fd: i32) -> (usize, usize) {
    #[cfg(not(unix))]
    let _ = fd;
    #[allow(unused_mut)]
    let mut cols: Option<usize> = None;
    #[allow(unused_mut)]
    let mut rows: Option<usize> = None;
    #[cfg(unix)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct Winsize {
            row: u16,
            col: u16,
            x: u16,
            y: u16,
        }
        #[cfg(target_os = "macos")]
        const TIOCGWINSZ: u64 = 0x4008_7468;
        #[cfg(not(target_os = "macos"))]
        const TIOCGWINSZ: u64 = 0x5413;
        let mut ws = Winsize::default();
        // SAFETY: `ioctl(TIOCGWINSZ)` writes a `Winsize` into the live local `ws`, whose layout matches the kernel struct.
        let rc = unsafe { ioctl(fd, TIOCGWINSZ, &mut ws as *mut Winsize) };
        if rc == 0 {
            if ws.col > 0 {
                cols = Some(ws.col as usize);
            }
            if ws.row > 0 {
                rows = Some(ws.row as usize);
            }
        }
    }
    let cols = cols
        .or_else(|| {
            std::env::var("COLUMNS")
                .ok()
                .and_then(|c| c.parse().ok())
                .filter(|&c| c > 0)
        })
        .unwrap_or(80);
    let rows = rows
        .or_else(|| {
            std::env::var("LINES")
                .ok()
                .and_then(|r| r.parse().ok())
                .filter(|&r| r > 0)
        })
        .unwrap_or(24);
    (cols, rows)
}

/// Terminal width of `fd` (`TIOCGWINSZ`), falling back to `$COLUMNS`, then 80.
pub fn terminal_columns(fd: i32) -> usize {
    terminal_size(fd).0
}

#[cfg(unix)]
#[repr(C)]
#[derive(Default)]
struct Rusage {
    utime: [i64; 2],
    stime: [i64; 2],
    maxrss: i64,
    rest: [i64; 13],
}

#[cfg(unix)]
extern "C" {
    fn getrusage(who: i32, usage: *mut Rusage) -> i32;
    fn getrlimit(resource: i32, rlim: *mut [u64; 2]) -> i32;
    fn setrlimit(resource: i32, rlim: *const [u64; 2]) -> i32;
}

/// Peak resident set size of this process in bytes (`ru_maxrss`; bytes on macOS, KiB on Linux).
pub fn resident_bytes() -> u64 {
    #[cfg(unix)]
    {
        let mut ru = Rusage::default();
        // SAFETY: `getrusage` writes into the live local `ru`, whose layout matches `struct rusage`.
        if unsafe { getrusage(0, &mut ru) } == 0 {
            let v = ru.maxrss.max(0) as u64;
            return if cfg!(target_os = "macos") {
                v
            } else {
                v * 1024
            };
        }
    }
    0
}

#[cfg(unix)]
extern "C" {
    fn getloadavg(loadavg: *mut f64, nelem: i32) -> i32;
}

/// One-minute system load average (the `System load average` profile counter).
pub fn load_average() -> f64 {
    #[cfg(unix)]
    {
        let mut l = [0f64; 3];
        // SAFETY: `getloadavg` writes at most 3 doubles into `l`, which has exactly 3 elements.
        if unsafe { getloadavg(l.as_mut_ptr(), 3) } >= 1 {
            return l[0];
        }
    }
    0.0
}

/// CPU seconds (user + system) consumed by this process so far.
pub fn cpu_seconds() -> f64 {
    #[cfg(unix)]
    {
        let mut ru = Rusage::default();
        // SAFETY: `getrusage` writes into the live local `ru`, whose layout matches `struct rusage`.
        if unsafe { getrusage(0, &mut ru) } == 0 {
            return (ru.utime[0] + ru.stime[0]) as f64 + (ru.utime[1] + ru.stime[1]) as f64 / 1e6;
        }
    }
    0.0
}

/// Cumulative host CPU ticks as `(total, idle)` on Linux.
pub fn system_cpu_ticks() -> Option<(u64, u64)> {
    #[cfg(target_os = "linux")]
    {
        parse_proc_stat_cpu(&std::fs::read_to_string("/proc/stat").ok()?)
    }
    #[cfg(target_os = "macos")]
    {
        macos_cpu_ticks()
    }
    #[cfg(windows)]
    {
        windows_cpu_ticks()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

/// Current host memory use in bytes on Linux.
pub fn system_memory_used_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        parse_meminfo_used(&std::fs::read_to_string("/proc/meminfo").ok()?)
    }
    #[cfg(target_os = "macos")]
    {
        let total = sysctl_u64("hw.memsize")?;
        let page = sysctl_u64("hw.pagesize").unwrap_or(4096);
        let free = sysctl_u64("vm.page_free_count")?;
        let spec = sysctl_u64("vm.page_speculative_count").unwrap_or(0);
        let purgeable = sysctl_u64("vm.page_purgeable_count").unwrap_or(0);
        let available = free.saturating_add(spec).saturating_add(purgeable);
        Some(total.saturating_sub(available.saturating_mul(page)))
    }
    #[cfg(windows)]
    {
        windows_memory_used_bytes()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

/// Cumulative network counters over non-loopback interfaces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetworkCounters {
    pub bytes_recv: u64,
    pub bytes_sent: u64,
    pub packets_recv: u64,
    pub packets_sent: u64,
}

/// Cumulative byte and packet counters (`NetworkMetricsCollector`); Linux only.
pub fn system_network_counters() -> Option<NetworkCounters> {
    #[cfg(target_os = "linux")]
    {
        parse_net_dev_counters(&std::fs::read_to_string("/proc/net/dev").ok()?)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_net_dev_counters(text: &str) -> Option<NetworkCounters> {
    let mut total = NetworkCounters::default();
    let mut found = false;
    for line in text.lines().skip(2) {
        let Some((iface, values)) = line.split_once(':') else {
            continue;
        };
        if iface.trim() == "lo" {
            continue;
        }
        let values: Vec<u64> = values
            .split_whitespace()
            .filter_map(|v| v.parse().ok())
            .collect();
        if values.len() < 10 {
            continue;
        }
        total.bytes_recv = total.bytes_recv.saturating_add(values[0]);
        total.packets_recv = total.packets_recv.saturating_add(values[1]);
        total.bytes_sent = total.bytes_sent.saturating_add(values[8]);
        total.packets_sent = total.packets_sent.saturating_add(values[9]);
        found = true;
    }
    found.then_some(total)
}

/// Cumulative received/transmitted bytes over non-loopback interfaces. On macOS a reading is
/// taken at most once a second (see below): other calls have none.
pub fn system_network_bytes() -> Option<(u64, u64)> {
    #[cfg(target_os = "linux")]
    {
        parse_net_dev(&std::fs::read_to_string("/proc/net/dev").ok()?)
    }
    #[cfg(target_os = "macos")]
    {
        // `netstat` is a process to start and a table to print: asked for at every sample of
        // the profile (five a second) it cost more CPU than the counters are worth, so it is
        // run once a second at most. Between runs there is no new reading (`None`), and the
        // profile takes its rate from the readings it has.
        static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        {
            let mut last = LAST
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if last.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(1)) {
                return None;
            }
            *last = Some(std::time::Instant::now());
        }
        let out = std::process::Command::new("netstat")
            .arg("-ib")
            .output()
            .ok()?;
        parse_netstat_ib(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(windows)]
    {
        windows_network_bytes()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

/// Current resident size of a process of this user, without starting `ps` (that is a process
/// to start at every sample of the profile).
#[cfg(target_os = "macos")]
fn macos_resident_bytes(pid: u32) -> Option<u64> {
    // SAFETY: an all-zero `proc_taskinfo` is a valid value of that plain-data struct.
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: `proc_pidinfo` writes at most `size` bytes into the live local `info`.
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTASKINFO,
            0,
            std::ptr::addr_of_mut!(info).cast::<libc::c_void>(),
            size,
        )
    };
    (written == size).then_some(info.pti_resident_size)
}

/// Current resident set size in bytes for a process on Linux.
pub fn process_resident_bytes(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        parse_vmrss(&std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?)
    }
    #[cfg(target_os = "macos")]
    if let Some(bytes) = macos_resident_bytes(pid) {
        return Some(bytes);
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // Bazel's `PsInfoCollector` reads worker memory from `ps` on non-Linux Unix.
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        parse_ps_rss(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(windows)]
    {
        windows_process_resident_bytes(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        None
    }
}

/// Current aggregate resident size of live persistent workers on supported platforms.
pub fn worker_resident_bytes() -> Option<u64> {
    let pids = zel_sandbox::worker::live_worker_pids();
    if pids.is_empty() {
        return Some(0);
    }
    #[cfg(target_os = "macos")]
    {
        let sizes: Vec<Option<u64>> = pids.iter().map(|p| macos_resident_bytes(*p)).collect();
        if sizes.iter().all(Option::is_some) {
            return Some(sizes.into_iter().flatten().sum());
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // One `ps` invocation covers every worker, so overhead does not grow with their count.
        let list: Vec<String> = pids.iter().map(|p| p.to_string()).collect();
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &list.join(",")])
            .output()
            .ok()?;
        return parse_ps_rss_sum(&String::from_utf8_lossy(&out.stdout));
    }
    #[cfg(not(all(unix, not(target_os = "linux"))))]
    {
        let (total, count) =
            pids.into_iter().fold(
                (0u64, 0usize),
                |(sum, count), pid| match process_resident_bytes(pid) {
                    Some(bytes) => (sum.saturating_add(bytes), count + 1),
                    None => (sum, count),
                },
            );
        (count > 0).then_some(total)
    }
}

/// CPU, memory and I/O `some avg10` pressure values on Linux.
pub fn pressure_stall_percentages() -> Option<BTreeMap<String, f64>> {
    #[cfg(target_os = "linux")]
    {
        let mut values = BTreeMap::new();
        for resource in ["cpu", "memory", "io"] {
            let text = std::fs::read_to_string(format!("/proc/pressure/{resource}")).ok()?;
            parse_pressure(resource, &text, &mut values);
        }
        Some(values)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Lifts soft `RLIMIT_NOFILE` and `RLIMIT_NPROC` up to their hard limits (`UnlimitResources` in
/// `blaze_util_posix.cc`, capped on macOS by `kern.maxfilesperproc` and `kern.maxprocperuid`).
pub fn unlimit_resources() {
    #[cfg(unix)]
    // SAFETY: `getrlimit`/`setrlimit` read and write only the live local two-word `rlimit` array.
    unsafe {
        #[cfg(target_os = "macos")]
        const RLIMIT_NOFILE: i32 = 8;
        #[cfg(not(target_os = "macos"))]
        const RLIMIT_NOFILE: i32 = 7;

        #[cfg(target_os = "macos")]
        const RLIMIT_NPROC: i32 = 7;
        #[cfg(not(target_os = "macos"))]
        const RLIMIT_NPROC: i32 = 6;

        let mut lim = [0u64; 2];
        if getrlimit(RLIMIT_NOFILE, &mut lim) == 0 {
            #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
            let mut target = lim[1];
            #[cfg(target_os = "macos")]
            {
                let cap = sysctl_i32("kern.maxfilesperproc")
                    .filter(|&n| n > 0)
                    .map(|n| n as u64)
                    .unwrap_or(10_240);
                if target > cap {
                    target = cap;
                }
            }
            if lim[0] < target {
                let next = [target, lim[1]];
                let _ = setrlimit(RLIMIT_NOFILE, &next);
            }
        }
        if getrlimit(RLIMIT_NPROC, &mut lim) == 0 {
            #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
            let mut target = lim[1];
            #[cfg(target_os = "macos")]
            if let Some(cap) = sysctl_i32("kern.maxprocperuid")
                .filter(|&n| n > 0)
                .map(|n| n as u64)
            {
                if target > cap {
                    target = cap;
                }
            }
            if lim[0] < target {
                let next = [target, lim[1]];
                let _ = setrlimit(RLIMIT_NPROC, &next);
            }
        }
    }
}

/// Raises the soft core-dump size limit to the hard limit (`--unlimit_coredumps` / `UnlimitCoredumps`).
pub fn unlimit_coredumps() {
    #[cfg(unix)]
    // SAFETY: `getrlimit`/`setrlimit` read and write only the live local two-word `rlimit` array.
    unsafe {
        const RLIMIT_CORE: i32 = 4;
        let mut lim = [0u64; 2];
        if getrlimit(RLIMIT_CORE, &mut lim) == 0 && lim[0] < lim[1] {
            let next = [lim[1], lim[1]];
            let _ = setrlimit(RLIMIT_CORE, &next);
        }
    }
}

#[cfg(target_os = "macos")]
extern "C" {
    fn sysctlbyname(
        name: *const std::os::raw::c_char,
        oldp: *mut std::ffi::c_void,
        oldlenp: *mut usize,
        newp: *mut std::ffi::c_void,
        newlen: usize,
    ) -> i32;
}

#[cfg(target_os = "macos")]
fn sysctl_u64(name: &str) -> Option<u64> {
    let c = std::ffi::CString::new(name).ok()?;
    let mut v: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let rc = unsafe {
        sysctlbyname(
            c.as_ptr(),
            &mut v as *mut u64 as *mut _,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then_some(v)
}

#[cfg(target_os = "macos")]
fn sysctl_i32(name: &str) -> Option<i32> {
    let c = std::ffi::CString::new(name).ok()?;
    let mut v: i32 = 0;
    let mut len = std::mem::size_of::<i32>();
    let rc = unsafe {
        sysctlbyname(
            c.as_ptr(),
            &mut v as *mut i32 as *mut _,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then_some(v)
}

/// Fraction (0.0..=1.0) of system memory that is free / available, if it can be determined.
pub fn free_memory_fraction() -> Option<f64> {
    #[cfg(target_os = "macos")]
    {
        let total = sysctl_u64("hw.memsize")? as f64;
        let page = sysctl_u64("hw.pagesize").unwrap_or(4096) as f64;
        let free = sysctl_u64("vm.page_free_count")? as f64;
        let spec = sysctl_u64("vm.page_speculative_count").unwrap_or(0) as f64;
        return Some(((free + spec) * page / total).min(1.0));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let (avail_kb, total_kb) = linux_available_and_total_kb()?;
        Some((avail_kb / total_kb).clamp(0.0, 1.0))
    }
}

#[cfg(not(target_os = "macos"))]
fn linux_available_and_total_kb() -> Option<(f64, f64)> {
    let t = std::fs::read_to_string("/proc/meminfo").ok()?;
    let get = |k: &str| -> Option<f64> {
        t.lines().find_map(|l| {
            l.strip_prefix(k)?
                .trim()
                .trim_end_matches("kB")
                .trim()
                .parse()
                .ok()
        })
    };
    let total = get("MemTotal:")?;
    if total <= 0.0 {
        return None;
    }
    let avail = match get("MemAvailable:") {
        Some(a) => a,
        None => {
            let active = get("Active:").unwrap_or(0.0);
            let inactive = get("Inactive:").unwrap_or(0.0);
            let slab = get("Slab:").unwrap_or(0.0);
            (total - active - 0.3 * inactive - 0.8 * slab).max(0.0)
        }
    };
    Some((avail, total))
}

/// Bazel `SystemMemoryPressureMonitor` / `--shutdown_on_low_sys_mem`: true when available
/// system memory is both `< 5%` of total RAM and `< 1 GiB`.
pub fn is_low_sys_mem() -> bool {
    #[cfg(target_os = "macos")]
    {
        let Some(total) = sysctl_u64("hw.memsize").map(|n| n as f64) else {
            return false;
        };
        if total <= 0.0 {
            return false;
        }
        let page = sysctl_u64("hw.pagesize").unwrap_or(4096) as f64;
        let Some(free) = sysctl_u64("vm.page_free_count").map(|n| n as f64) else {
            return false;
        };
        let spec = sysctl_u64("vm.page_speculative_count").unwrap_or(0) as f64;
        let avail_bytes = (free + spec) * page;
        (avail_bytes / total) < 0.05 && avail_bytes < (1024.0 * 1024.0 * 1024.0)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let Some((avail_kb, total_kb)) = linux_available_and_total_kb() else {
            return false;
        };
        (avail_kb / total_kb) < 0.05 && avail_kb < (1024.0 * 1024.0)
    }
}

#[cfg(target_os = "macos")]
extern "C" {
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
}

/// `--macos_qos_class`: applies the QoS class to the calling thread (inherited by threads and
/// child processes created afterwards). Returns false for an unknown class name.
pub fn set_macos_qos_class(name: &str) -> bool {
    let class: u32 = match name {
        "user-interactive" => 0x21,
        "user-initiated" => 0x19,
        "default" => 0x15,
        "utility" => 0x11,
        "background" => 0x09,
        _ => return false,
    };
    #[cfg(target_os = "macos")]
    unsafe {
        pthread_set_qos_class_self_np(class, 0);
    }
    let _ = class;
    true
}

#[cfg(target_os = "linux")]
extern "C" {
    fn sched_setscheduler(pid: i32, policy: i32, param: *const i32) -> i32;
    fn syscall(num: i64, ...) -> i64;
}

/// `--batch_cpu_scheduling`: `SCHED_BATCH` for this process (Linux only; no-op elsewhere).
pub fn set_batch_cpu_scheduling() {
    #[cfg(target_os = "linux")]
    {
        let param: i32 = 0;
        // SAFETY: `sched_setscheduler` reads one `i32` from the live local `param`, the layout of `struct sched_param`.
        unsafe {
            sched_setscheduler(0, 3, &param);
        }
    }
}

/// `--io_nice_level=N`: best-effort I/O priority level N (0..=7) for this process (Linux only).
pub fn set_io_nice_level(level: i32) {
    #[cfg(target_os = "linux")]
    {
        if !(0..=7).contains(&level) {
            return;
        }
        #[cfg(target_arch = "x86_64")]
        const SYS_IOPRIO_SET: i64 = 251;
        #[cfg(target_arch = "aarch64")]
        const SYS_IOPRIO_SET: i64 = 30;
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        // SAFETY: `ioprio_set` is a raw syscall taking only integers; failure is ignored on purpose (best effort).
        unsafe {
            syscall(SYS_IOPRIO_SET, 1i64, 0i64, ((2i64) << 13) | level as i64);
        }
    }
    let _ = level;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    #[test]
    fn process_alive_reaps_exited_child_zombie_immediately() {
        let child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn sh");
        let pid = child.id() as i32;
        std::mem::forget(child);

        let deadline = Instant::now() + Duration::from_secs(5);
        while process_alive(pid) {
            assert!(
                Instant::now() < deadline,
                "process_alive({pid}) treated an exited unwaited child zombie as alive"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!process_alive(pid));
    }
}

/// Spawns `cmd` without letting the child inherit this process's own stdio handles (they may be a
/// log file, such as the daemon's `server/jvm.out`, that must close when this process exits).
#[cfg(windows)]
pub fn spawn_without_inherited_stdio(
    cmd: &mut std::process::Command,
) -> std::io::Result<std::process::Child> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> *mut core::ffi::c_void;
        fn GetHandleInformation(h_object: *mut core::ffi::c_void, lpdw_flags: *mut u32) -> i32;
        fn SetHandleInformation(
            h_object: *mut core::ffi::c_void,
            dw_mask: u32,
            dw_flags: u32,
        ) -> i32;
    }
    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    let invalid = (-1isize) as *mut core::ffi::c_void;

    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    struct Restore([(*mut core::ffi::c_void, u32); 3]);
    impl Drop for Restore {
        fn drop(&mut self) {
            for &(h, old) in &self.0 {
                if !h.is_null() {
                    unsafe {
                        let _ =
                            SetHandleInformation(h, HANDLE_FLAG_INHERIT, old & HANDLE_FLAG_INHERIT);
                    }
                }
            }
        }
    }
    let mut saved = [(std::ptr::null_mut(), 0u32); 3];
    for (i, id) in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
        .into_iter()
        .enumerate()
    {
        let h = unsafe { GetStdHandle(id) };
        if !h.is_null() && h != invalid {
            let mut flags = 0u32;
            if unsafe { GetHandleInformation(h, &mut flags) } != 0 {
                saved[i] = (h, flags);
                unsafe {
                    let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
    }
    let _restore = Restore(saved);
    cmd.spawn()
}

#[cfg(target_os = "macos")]
fn macos_cpu_ticks() -> Option<(u64, u64)> {
    extern "C" {
        fn mach_host_self() -> u32;
        fn host_statistics(host: u32, flavor: i32, info: *mut i32, count: *mut u32) -> i32;
    }
    const HOST_CPU_LOAD_INFO: i32 = 3;
    // Ticks are ordered user, system, idle, nice.
    let mut ticks = [0i32; 4];
    let mut count = 4u32;
    // `mach_host_self` hands out a new send right on every call; take it once.
    static HOST: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let host = *HOST.get_or_init(|| unsafe { mach_host_self() });
    let rc = unsafe { host_statistics(host, HOST_CPU_LOAD_INFO, ticks.as_mut_ptr(), &mut count) };
    if rc != 0 {
        return None;
    }
    let t: Vec<u64> = ticks.iter().map(|v| *v as u32 as u64).collect();
    Some((t.iter().sum(), t[2]))
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    #[repr(C)]
    pub struct MemoryStatusEx {
        pub length: u32,
        pub memory_load: u32,
        pub total_phys: u64,
        pub avail_phys: u64,
        pub total_page_file: u64,
        pub avail_page_file: u64,
        pub total_virtual: u64,
        pub avail_virtual: u64,
        pub avail_extended_virtual: u64,
    }
    #[repr(C)]
    pub struct ProcessMemoryCounters {
        pub cb: u32,
        pub page_fault_count: u32,
        pub peak_working_set_size: usize,
        pub working_set_size: usize,
        pub quota_peak_paged_pool_usage: usize,
        pub quota_paged_pool_usage: usize,
        pub quota_peak_non_paged_pool_usage: usize,
        pub quota_non_paged_pool_usage: usize,
        pub pagefile_usage: usize,
        pub peak_pagefile_usage: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        pub fn GetSystemTimes(idle: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
        pub fn GlobalMemoryStatusEx(status: *mut MemoryStatusEx) -> i32;
        pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        pub fn CloseHandle(handle: *mut c_void) -> i32;
        pub fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }
    #[link(name = "iphlpapi")]
    extern "system" {
        pub fn GetIfTable(table: *mut u8, size: *mut u32, order: i32) -> u32;
    }
}

/// Cumulative host CPU ticks (100ns units) as `(total, idle)`.
#[cfg(windows)]
fn windows_cpu_ticks() -> Option<(u64, u64)> {
    let (mut idle, mut kernel, mut user) = (0u64, 0u64, 0u64);
    if unsafe { win::GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    // Kernel time already includes idle time.
    Some((kernel.saturating_add(user), idle))
}

#[cfg(windows)]
fn windows_memory_used_bytes() -> Option<u64> {
    let mut status: win::MemoryStatusEx = unsafe { std::mem::zeroed() };
    status.length = std::mem::size_of::<win::MemoryStatusEx>() as u32;
    if unsafe { win::GlobalMemoryStatusEx(&mut status) } == 0 {
        return None;
    }
    Some(status.total_phys.saturating_sub(status.avail_phys))
}

#[cfg(windows)]
fn windows_process_resident_bytes(pid: u32) -> Option<u64> {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    let handle = unsafe { win::OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut counters: win::ProcessMemoryCounters = unsafe { std::mem::zeroed() };
    counters.cb = std::mem::size_of::<win::ProcessMemoryCounters>() as u32;
    let ok = unsafe { win::K32GetProcessMemoryInfo(handle, &mut counters, counters.cb) } != 0;
    unsafe { win::CloseHandle(handle) };
    ok.then_some(counters.working_set_size as u64)
}

#[cfg(windows)]
fn windows_network_bytes() -> Option<(u64, u64)> {
    static TOTALS: std::sync::Mutex<Option<IfTotals>> = std::sync::Mutex::new(None);
    let mut size = 0u32;
    // The first call reports the required size (ERROR_INSUFFICIENT_BUFFER).
    unsafe { win::GetIfTable(std::ptr::null_mut(), &mut size, 0) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    if unsafe { win::GetIfTable(buf.as_mut_ptr(), &mut size, 0) } != 0 {
        return None;
    }
    let rows = parse_if_table(&buf)?;
    let mut guard = TOTALS.lock().ok()?;
    Some(guard.get_or_insert_with(IfTotals::default).add(&rows))
}

/// Growth of a 32-bit octet counter between two samples. A decrease is a rollover only when the
/// previous value was near `u32::MAX` and the wrapped growth is plausible for one sampling
/// interval (under 1 GiB); any other decrease is an adapter reset and adds nothing.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn counter_delta(last: u32, now: u32) -> u64 {
    if now >= last {
        return (now - last) as u64;
    }
    let wrapped = now.wrapping_sub(last);
    if last > u32::MAX / 4 * 3 && wrapped < (1 << 30) {
        wrapped as u64
    } else {
        0
    }
}

/// Per-interface 64-bit running totals built from the 32-bit `MIB_IFROW` octet counters.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
#[derive(Default)]
struct IfTotals {
    last: std::collections::HashMap<u32, (u32, u32)>,
    rx: u64,
    tx: u64,
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
impl IfTotals {
    /// Adds each interface's growth since the previous call and returns the cumulative
    /// `(rx, tx)`. Deltas are per interface so one adapter's counter never masks another's. A
    /// counter that went backwards is either a 32-bit rollover or an adapter reset (see
    /// `counter_delta`). Interfaces missing from the table are forgotten, so a reused interface index
    /// is never differenced against another adapter's old counters.
    fn add(&mut self, rows: &[(u32, u32, u32)]) -> (u64, u64) {
        let mut seen = std::collections::HashMap::with_capacity(rows.len());
        for &(index, rx, tx) in rows {
            if let Some(&(last_rx, last_tx)) = self.last.get(&index) {
                self.rx += counter_delta(last_rx, rx);
                self.tx += counter_delta(last_tx, tx);
            }
            seen.insert(index, (rx, tx));
        }
        self.last = seen;
        (self.rx, self.tx)
    }
}

/// Parses a `MIB_IFTABLE` into `(interface index, in octets, out octets)` rows, skipping
/// software loopback interfaces. Row layout (`MIB_IFROW`, 860 bytes): index at 512, type at
/// 516, `dwInOctets` at 552, `dwOutOctets` at 576. The counters are 32-bit and wrap.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn parse_if_table(buf: &[u8]) -> Option<Vec<(u32, u32, u32)>> {
    const ROW: usize = 860;
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    let u32_at = |off: usize| -> Option<u32> {
        Some(u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?))
    };
    let count = u32_at(0)? as usize;
    let mut rows = Vec::new();
    for i in 0..count {
        let base = 4 + i * ROW;
        let (Some(index), Some(kind), Some(rx), Some(tx)) = (
            u32_at(base + 512),
            u32_at(base + 516),
            u32_at(base + 552),
            u32_at(base + 576),
        ) else {
            break;
        };
        if kind != IF_TYPE_SOFTWARE_LOOPBACK {
            rows.push((index, rx, tx));
        }
    }
    (!rows.is_empty()).then_some(rows)
}

/// Parses `ps -o rss=` output (kibibytes) into bytes.
#[cfg_attr(not(any(all(unix, not(target_os = "linux")), test)), allow(dead_code))]
fn parse_ps_rss(text: &str) -> Option<u64> {
    let kb: u64 = text.split_whitespace().next()?.parse().ok()?;
    Some(kb.saturating_mul(1024))
}

/// Sums the kibibyte values of `ps -o rss=` output with one line per process, as bytes.
#[cfg_attr(not(any(all(unix, not(target_os = "linux")), test)), allow(dead_code))]
fn parse_ps_rss_sum(text: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut found = false;
    for line in text.lines() {
        if let Ok(kb) = line.trim().parse::<u64>() {
            total = total.saturating_add(kb.saturating_mul(1024));
            found = true;
        }
    }
    found.then_some(total)
}

/// Sums `Ibytes`/`Obytes` over the `<Link#N>` row of every non-loopback interface in
/// `netstat -ib` output. Columns are indexed from the end because `Address` can be empty.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn parse_netstat_ib(text: &str) -> Option<(u64, u64)> {
    let mut lines = text.lines();
    let header: Vec<&str> = lines.next()?.split_whitespace().collect();
    let ib_from_end = header.len() - header.iter().position(|h| *h == "Ibytes")?;
    let ob_from_end = header.len() - header.iter().position(|h| *h == "Obytes")?;
    let (mut rx, mut tx, mut found) = (0u64, 0u64, false);
    for line in lines {
        let cols: Vec<&str> = line.split_whitespace().collect();
        let Some(name) = cols.first() else { continue };
        if name.starts_with("lo") || !cols.iter().any(|c| c.starts_with("<Link#")) {
            continue;
        }
        let n = cols.len();
        if n < ib_from_end.max(ob_from_end) {
            continue;
        }
        if let (Ok(r), Ok(t)) = (
            cols[n - ib_from_end].parse::<u64>(),
            cols[n - ob_from_end].parse::<u64>(),
        ) {
            rx = rx.saturating_add(r);
            tx = tx.saturating_add(t);
            found = true;
        }
    }
    found.then_some((rx, tx))
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_proc_stat_cpu(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().find(|line| line.starts_with("cpu "))?;
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse().ok())
        .collect();
    if values.len() < 4 {
        return None;
    }
    let total = values.iter().take(8).copied().sum();
    let idle = values[3].saturating_add(values.get(4).copied().unwrap_or(0));
    Some((total, idle))
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_meminfo_used(text: &str) -> Option<u64> {
    let values: BTreeMap<&str, u64> = text
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let kb = value.split_whitespace().next()?.parse().ok()?;
            Some((key, kb))
        })
        .collect();
    let total = values.get("MemTotal")?;
    let available = values.get("MemAvailable")?;
    Some(total.saturating_sub(*available).saturating_mul(1024))
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_net_dev(text: &str) -> Option<(u64, u64)> {
    let mut rx = 0u64;
    let mut tx = 0u64;
    let mut found = false;
    for line in text.lines().skip(2) {
        let Some((iface, values)) = line.split_once(':') else {
            continue;
        };
        if iface.trim() == "lo" {
            continue;
        }
        let values: Vec<u64> = values
            .split_whitespace()
            .filter_map(|v| v.parse().ok())
            .collect();
        if values.len() < 9 {
            continue;
        }
        rx = rx.saturating_add(values[0]);
        tx = tx.saturating_add(values[8]);
        found = true;
    }
    found.then_some((rx, tx))
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_vmrss(text: &str) -> Option<u64> {
    let kb = text.lines().find_map(|line| {
        let rest = line.strip_prefix("VmRSS:")?;
        rest.split_whitespace().next()?.parse::<u64>().ok()
    })?;
    Some(kb.saturating_mul(1024))
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_pressure(resource: &str, text: &str, values: &mut BTreeMap<String, f64>) {
    for metric in ["some", "full"] {
        if resource == "cpu" && metric == "full" {
            continue;
        }
        let Some(line) = text
            .lines()
            .find(|line| line.starts_with(&format!("{metric} ")))
        else {
            continue;
        };
        let Some(avg10) = line.split_whitespace().find_map(|item| {
            let value = item.strip_prefix("avg10=")?;
            value.parse::<f64>().ok()
        }) else {
            continue;
        };
        let key = if resource == "cpu" {
            "cpu".to_string()
        } else {
            format!("{resource}-{metric}")
        };
        values.insert(key, avg10);
    }
}

#[cfg(test)]
mod proc_parser_tests {
    use super::*;

    #[test]
    fn standard_terminal_env_matches_bazel() {
        assert!(standard_terminal_env("xterm-256color", false));
        for t in ["", "dumb", "emacs", "xterm-mono", "symbolics", "9term"] {
            assert!(!standard_terminal_env(t, false), "{t}");
        }
        assert!(!standard_terminal_env("xterm", true));
        assert!(standard_terminal_env("eterm-color", true));
    }

    #[test]
    fn parses_proc_stat_cpu() {
        let text = "cpu  100 10 50 800 40 0 0 0 0 0\ncpu0 1 1 1 1 1\n";
        // total sums the first eight fields; idle is idle + iowait.
        assert_eq!(parse_proc_stat_cpu(text), Some((1000, 840)));
        assert_eq!(parse_proc_stat_cpu("cpu  1 2\n"), None);
        assert_eq!(parse_proc_stat_cpu(""), None);
    }

    #[test]
    fn parses_meminfo_used() {
        let text = "MemTotal:       1000 kB\nMemFree: 10 kB\nMemAvailable:    400 kB\n";
        assert_eq!(parse_meminfo_used(text), Some(600 * 1024));
        assert_eq!(parse_meminfo_used("MemTotal: 1 kB\n"), None);
    }

    #[test]
    fn parses_net_dev_excluding_loopback() {
        let text = "Inter-|   Receive\n face |bytes\n    lo: 999 1 0 0 0 0 0 0 999 1 0 0 0 0 0 0\n  eth0: 100 1 0 0 0 0 0 0 200 1 0 0 0 0 0 0\n  eth1: 5 1 0 0 0 0 0 0 7 1 0 0 0 0 0 0\n";
        assert_eq!(parse_net_dev(text), Some((105, 207)));
        let only_lo = "h\nh\n    lo: 1 1 0 0 0 0 0 0 1 1 0 0 0 0 0 0\n";
        assert_eq!(parse_net_dev(only_lo), None);
    }

    #[test]
    fn parses_worker_rss_and_aggregates() {
        let a = parse_vmrss("Name: x\nVmRSS:\t   2048 kB\n").unwrap();
        let b = parse_vmrss("VmRSS: 1 kB\n").unwrap();
        assert_eq!(a, 2048 * 1024);
        assert_eq!(a + b, 2049 * 1024);
        assert_eq!(parse_vmrss("Name: x\n"), None);
    }

    #[test]
    fn parses_windows_if_table_excluding_loopback() {
        let mut buf = vec![0u8; 4 + 3 * 860];
        buf[..4].copy_from_slice(&3u32.to_le_bytes());
        for (i, (kind, rx, tx)) in [(24u32, 999u32, 999u32), (6, 100, 200), (71, 5, 7)]
            .into_iter()
            .enumerate()
        {
            let base = 4 + i * 860;
            buf[base + 512..base + 516].copy_from_slice(&(i as u32 + 1).to_le_bytes());
            buf[base + 516..base + 520].copy_from_slice(&kind.to_le_bytes());
            buf[base + 552..base + 556].copy_from_slice(&rx.to_le_bytes());
            buf[base + 576..base + 580].copy_from_slice(&tx.to_le_bytes());
        }
        assert_eq!(parse_if_table(&buf), Some(vec![(2, 100, 200), (3, 5, 7)]));
        assert_eq!(parse_if_table(&buf[..4 + 100]), None);
        assert_eq!(parse_if_table(&[]), None);
    }

    #[test]
    fn counter_delta_distinguishes_rollover_from_reset() {
        assert_eq!(counter_delta(100, 160), 60);
        // Crossing 2^32: 4,284,967,296 -> 15,000,000 transferred 25,000,000 bytes.
        assert_eq!(counter_delta(4_284_967_296, 15_000_000), 25_000_000);
        // Reset from a mid-range value, or to zero from a large one, adds nothing.
        assert_eq!(counter_delta(1_000_000, 10), 0);
        assert_eq!(counter_delta(2_000_000_000, 5), 0);
    }

    #[test]
    fn if_totals_are_per_interface_and_ignore_resets_and_reused_indexes() {
        let mut t = IfTotals::default();
        assert_eq!(t.add(&[(1, 100, 0), (2, 50, 50)]), (0, 0));
        // Interface 1 reset (counter went backwards); interface 2 advanced normally.
        assert_eq!(t.add(&[(1, 10, 5), (2, 60, 70)]), (10, 25));
        // Interface 2 disappears and index 2 comes back as a different adapter.
        assert_eq!(t.add(&[(1, 20, 5)]), (20, 25));
        assert_eq!(t.add(&[(1, 20, 5), (2, 9_000, 9_000)]), (20, 25));
    }

    #[test]
    fn parses_ps_rss_kib() {
        assert_eq!(parse_ps_rss("  2048\n"), Some(2048 * 1024));
        assert_eq!(parse_ps_rss(""), None);
        assert_eq!(parse_ps_rss_sum("  10\n 5\n"), Some(15 * 1024));
        assert_eq!(parse_ps_rss_sum("\n"), None);
    }

    #[test]
    fn parses_netstat_ib_excluding_loopback() {
        let text = "Name       Mtu   Network       Address            Ipkts Ierrs     Ibytes    Opkts Oerrs     Obytes  Coll\n\
lo0        16384 <Link#1>                          10     0        999       10     0        999     0\n\
lo0        16384 127           127.0.0.1           10     -        999       10     -        999     -\n\
en0        1500  <Link#6>    aa:bb:cc:dd:ee:ff     50     0        100       40     0        200     0\n\
en0        1500  192.168.1     192.168.1.5         50     -        100       40     -        200     -\n\
utun0      1380  <Link#9>                           5     0          7        6     0          9     0\n";
        assert_eq!(parse_netstat_ib(text), Some((107, 209)));
        assert_eq!(parse_netstat_ib("Name Ibytes Obytes\n"), None);
    }

    #[test]
    fn parses_pressure_lines() {
        let mut v = BTreeMap::new();
        parse_pressure("cpu", "some avg10=1.50 avg60=0 avg300=0 total=1\n", &mut v);
        parse_pressure(
            "io",
            "some avg10=2.25 avg60=0 avg300=0 total=1\nfull avg10=0.75 avg60=0 avg300=0 total=1\n",
            &mut v,
        );
        assert_eq!(v.get("cpu"), Some(&1.5));
        assert_eq!(v.get("io-some"), Some(&2.25));
        assert_eq!(v.get("io-full"), Some(&0.75));
        assert_eq!(v.len(), 3);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn passwd_user_name_resolves_the_current_user() {
        assert!(passwd_user_name().is_some_and(|u| !u.is_empty()));
    }
}
