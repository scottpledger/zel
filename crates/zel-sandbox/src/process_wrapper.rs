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

//! Port of `src/main/tools/process-wrapper*.cc` (the legacy wrapper that Bazel uses on Unix):
//!
//! * option parsing (`-g/--graceful_sigterm`, `-t/--timeout`, `-k/--kill_delay`, `-o/--stdout`,
//!   `-e/--stderr`, `-s/--stats`, `-d/--debug`, `--`) with getopt's `+:` semantics and the same
//!   usage errors,
//! * the child runs in its own session/process group with `umask(022)`,
//! * a timeout delivers `SIGTERM` to the whole group, waits `kill_delay` seconds and then sends
//!   `SIGKILL`; the wrapper then reports termination by `SIGALRM` (exit status 142 as seen by a
//!   parent), exactly like the C++ wrapper that re-raises the last signal,
//! * after the child exits the whole process group is killed (orphan cleanup),
//! * resource usage of the child (`wait4`) written as an `ExecutionStatistics` protobuf
//!   (`src/main/protobuf/execution_statistics.proto`).

use std::fs::OpenOptions;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
mod spawn;

/// `SIGINT` / `SIGPIPE` / `SIGALRM` / `SIGTERM` / `SIGKILL` numbers (identical on Linux and macOS).
pub const SIGINT: i32 = 2;
pub const SIGKILL: i32 = 9;
pub const SIGPIPE: i32 = 13;
pub const SIGALRM: i32 = 14;
pub const SIGTERM: i32 = 15;

#[cfg(unix)]
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Timeval {
    tv_sec: i64,
    tv_usec: i32,
}
#[cfg(unix)]
#[cfg(not(target_os = "macos"))]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Timeval {
    tv_sec: i64,
    tv_usec: i64,
}

#[cfg(unix)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rusage {
    ru_utime: Timeval,
    ru_stime: Timeval,
    ru_maxrss: i64,
    ru_ixrss: i64,
    ru_idrss: i64,
    ru_isrss: i64,
    ru_minflt: i64,
    ru_majflt: i64,
    ru_nswap: i64,
    ru_inblock: i64,
    ru_oublock: i64,
    ru_msgsnd: i64,
    ru_msgrcv: i64,
    ru_nsignals: i64,
    ru_nvcsw: i64,
    ru_nivcsw: i64,
}

#[cfg(unix)]
#[repr(C)]
#[derive(Clone, Copy)]
struct SigSet {
    #[cfg(target_os = "macos")]
    bits: u32,
    #[cfg(not(target_os = "macos"))]
    bits: [usize; 16],
}

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
    fn getpid() -> i32;
    fn setsid() -> i32;
    fn umask(mask: u32) -> u32;
    fn signal(sig: i32, handler: usize) -> usize;
    fn sigemptyset(set: *mut SigSet) -> i32;
    fn sigaddset(set: *mut SigSet, signum: i32) -> i32;
    fn sigprocmask(how: i32, set: *const SigSet, oldset: *mut SigSet) -> i32;
    fn wait4(pid: i32, status: *mut i32, options: i32, rusage: *mut Rusage) -> i32;
    #[cfg(target_os = "linux")]
    fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
}

#[cfg(all(unix, not(target_os = "macos")))]
const WNOHANG: i32 = 1;

#[cfg(target_os = "macos")]
#[repr(C)]
struct Kevent {
    ident: usize,
    filter: i16,
    flags: u16,
    fflags: u32,
    data: isize,
    udata: *mut std::ffi::c_void,
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[cfg(target_os = "macos")]
extern "C" {
    fn kqueue() -> i32;
    fn kevent(
        fd: i32,
        changes: *const Kevent,
        nchanges: i32,
        events: *mut Kevent,
        nevents: i32,
        timeout: *const Timespec,
    ) -> i32;
    fn close(fd: i32) -> i32;
}

#[cfg(target_os = "macos")]
struct DarwinExitWatcher {
    fd: i32,
    exited: bool,
}

#[cfg(target_os = "macos")]
impl DarwinExitWatcher {
    fn new(pid: i32) -> std::io::Result<Self> {
        let fd = unsafe { kqueue() };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut watcher = Self { fd, exited: false };
        let change = Kevent {
            ident: pid as usize,
            filter: -5,                      // EVFILT_PROC
            flags: 0x0001 | 0x0004 | 0x0010, // EV_ADD | EV_ENABLE | EV_ONESHOT
            fflags: 0x80000000,              // NOTE_EXIT
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let result = unsafe { kevent(fd, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if result < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(3) {
                watcher.exited = true;
            } else {
                return Err(error);
            }
        }
        Ok(watcher)
    }

    /// Blocks until the child exits or `wait` elapses; `kevent` wakes as soon as it exits.
    fn exited(&mut self, wait: Duration) -> std::io::Result<bool> {
        if self.exited {
            return Ok(true);
        }
        let mut event = Kevent {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let timeout = Timespec {
            tv_sec: wait.as_secs() as i64,
            tv_nsec: i64::from(wait.subsec_nanos()),
        };
        let result = unsafe { kevent(self.fd, std::ptr::null(), 0, &mut event, 1, &timeout) };
        if result < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(error);
        }
        if result > 0 && event.flags & 0x4000 != 0 {
            return Err(std::io::Error::from_raw_os_error(event.data as i32));
        }
        self.exited = result > 0;
        Ok(self.exited)
    }
}

#[cfg(target_os = "macos")]
impl Drop for DarwinExitWatcher {
    fn drop(&mut self) {
        unsafe {
            let _ = close(self.fd);
        }
    }
}

#[cfg(target_os = "macos")]
fn darwin_reap_group(pid: i32, status: &mut i32, usage: &mut Rusage) -> std::io::Result<()> {
    let mut found = false;
    loop {
        let mut child_status = 0;
        let mut child_usage = Rusage::default();
        let result = unsafe { wait4(-pid, &mut child_status, 0, &mut child_usage) };
        if result < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if error.raw_os_error() == Some(10) && found {
                return Ok(());
            }
            return Err(error);
        }
        if result == pid {
            *status = child_status;
            *usage = child_usage;
            found = true;
        }
    }
}

#[cfg(target_os = "macos")]
fn darwin_watch_child(pid: i32) -> std::io::Result<DarwinExitWatcher> {
    DarwinExitWatcher::new(pid).map_err(|error| {
        unsafe {
            let _ = kill(-pid, SIGKILL);
            let _ = wait4(pid, std::ptr::null_mut(), 0, std::ptr::null_mut());
        }
        error
    })
}

#[cfg(target_os = "macos")]
fn darwin_child_exited(
    watcher: &mut DarwinExitWatcher,
    pid: i32,
    wait: Duration,
) -> std::io::Result<bool> {
    watcher.exited(wait).map_err(|error| {
        darwin_kill_pgrp_members(pid, SIGKILL);
        let _ = darwin_reap_group(pid, &mut 0, &mut Rusage::default());
        error
    })
}

/// Longest the wait loop in [`run`] blocks before it re-checks the cancel flags and signals.
/// Those are plain atomics set by other threads, so nothing can wake the loop; the child's own
/// exit does wake it at once (`pidfd` / `kevent`), so this only bounds cancel latency.
#[cfg(unix)]
const CANCEL_POLL: Duration = Duration::from_millis(5);

/// How long the wait loop may block: until the next deadline it owns (timeout, SIGKILL after
/// the kill delay), at most [`CANCEL_POLL`].
#[cfg(unix)]
fn wait_slice(
    started: Instant,
    timeout: Option<Duration>,
    timed_out: bool,
    term_sent: Option<Instant>,
    kill_delay: Duration,
    killed: bool,
) -> Duration {
    let mut slice = CANCEL_POLL;
    if let Some(t) = timeout.filter(|_| !timed_out) {
        slice = slice.min(t.saturating_sub(started.elapsed()));
    }
    if let Some(at) = term_sent.filter(|_| !killed) {
        slice = slice.min(kill_delay.saturating_sub(at.elapsed()));
    }
    slice
}

/// Linux exit watcher: a `pidfd` that becomes readable when the child exits. `None` (kernel
/// before 5.3, or a sandbox that blocks `pidfd_open`) keeps the old 500 µs polling.
#[cfg(target_os = "linux")]
struct PidFd(Option<std::os::fd::OwnedFd>);

#[cfg(target_os = "linux")]
impl PidFd {
    fn open(pid: i32) -> Self {
        use std::os::fd::FromRawFd;
        // SAFETY: `pidfd_open(pid, 0)` takes plain integers; a non-negative result is a new fd
        // that nothing else owns.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        Self((fd >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) }))
    }

    /// Returns after the child exited, `wait` elapsed or a signal arrived.
    fn wait(&self, wait: Duration) {
        use std::os::fd::AsRawFd;
        let Some(fd) = &self.0 else {
            std::thread::sleep(Duration::from_micros(500));
            return;
        };
        let mut p = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ts = libc::timespec {
            tv_sec: wait.as_secs() as libc::time_t,
            tv_nsec: wait.subsec_nanos() as _,
        };
        // SAFETY: one valid `pollfd` and a valid timeout; no signal mask change.
        unsafe { libc::ppoll(&mut p, 1, &ts, std::ptr::null()) };
    }
}

#[cfg(unix)]
static GOT_SIGTERM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_wrapper_sigterm(sig: i32) {
    #[cfg(target_os = "linux")]
    // SAFETY: `signal` re-arms our own `extern "C"` handler; plain integers and a function address.
    unsafe {
        let _ = signal(sig, on_wrapper_sigterm as *const () as usize);
    }
    record_wrapper_signal(sig);
    GOT_SIGTERM.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(unix)]
struct SigtermGuard {
    installed: bool,
    prev: usize,
}

#[cfg(unix)]
impl SigtermGuard {
    fn install(enable: bool) -> Self {
        GOT_SIGTERM.store(false, std::sync::atomic::Ordering::SeqCst);
        if !enable {
            return Self {
                installed: false,
                prev: 0,
            };
        }
        // SAFETY: `signal` installs our own `extern "C"` handler; plain integers and a function address.
        let prev = unsafe { signal(SIGTERM, on_wrapper_sigterm as *const () as usize) };
        Self {
            installed: prev != usize::MAX,
            prev,
        }
    }
}

#[cfg(unix)]
impl Drop for SigtermGuard {
    fn drop(&mut self) {
        if self.installed {
            // SAFETY: `signal` restores the handler value `signal` returned earlier.
            unsafe {
                let _ = signal(SIGTERM, self.prev);
            }
        }
    }
}

/// Async-signal-safe child reset (`ClearSignalMask` in `process-tools.cc`): restores default
/// disposition (`SIG_DFL`) for catchable signals (including `SIGPIPE`, which Rust sets to
/// `SIG_IGN`) and clears the signal mask before `exec`.
///
/// # Safety
/// Intended to be called in a forked child process prior to `exec`.
#[cfg(unix)]
pub unsafe fn reset_child_signals_and_mask() {
    unsafe {
        #[cfg(target_os = "macos")]
        const MAX_SIG: i32 = 31;
        #[cfg(not(target_os = "macos"))]
        const MAX_SIG: i32 = 64;
        #[cfg(target_os = "macos")]
        const SIGSTOP_NUM: i32 = 17;
        #[cfg(not(target_os = "macos"))]
        const SIGSTOP_NUM: i32 = 19;
        #[cfg(target_os = "macos")]
        const SIG_SETMASK: i32 = 3;
        #[cfg(not(target_os = "macos"))]
        const SIG_SETMASK: i32 = 2;

        for sig in 1..=MAX_SIG {
            if sig == SIGKILL || sig == SIGSTOP_NUM {
                continue;
            }
            #[cfg(target_os = "linux")]
            if sig == 32 || sig == 33 {
                // NPTL internal signals on glibc/musl.
                continue;
            }
            let _ = signal(sig, 0);
        }
        let mut empty: SigSet = std::mem::zeroed();
        let _ = sigemptyset(&mut empty);
        let _ = sigprocmask(SIG_SETMASK, &empty, std::ptr::null_mut());
    }
}

/// Restores `SIG_DFL`, unblocks `sig`, and sends `sig` to the current process (`KillMyself`).
///
/// # Safety
/// Must be called with a valid POSIX signal number right before terminating the current process.
#[cfg(unix)]
pub unsafe fn reraise_signal_to_self(sig: i32) {
    unsafe {
        #[cfg(target_os = "macos")]
        const SIG_UNBLOCK: i32 = 2;
        #[cfg(not(target_os = "macos"))]
        const SIG_UNBLOCK: i32 = 1;

        let _ = signal(sig, 0);
        let mut set: SigSet = std::mem::zeroed();
        let _ = sigemptyset(&mut set);
        let _ = sigaddset(&mut set, sig);
        let _ = sigprocmask(SIG_UNBLOCK, &set, std::ptr::null_mut());
        let _ = kill(getpid(), sig);
    }
}

#[cfg(any(windows, test))]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileTime {
    dw_low_date_time: u32,
    dw_high_date_time: u32,
}

#[cfg(any(windows, test))]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[cfg(any(windows, test))]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[cfg(any(windows, test))]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

/// Converts a Windows `FILETIME` pair `(dwLowDateTime, dwHighDateTime)` into a 64-bit count of
/// 100-nanosecond intervals.
pub fn filetime_to_u64(low: u32, high: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

/// Converts Windows `GetProcessTimes` kernel and user durations (in 100-ns ticks) into
/// [`ResourceUsage`] (`utime` / `stime` seconds and microseconds).
pub fn resource_usage_from_windows_times(kernel_100ns: u64, user_100ns: u64) -> ResourceUsage {
    let user_us = user_100ns / 10;
    let kernel_us = kernel_100ns / 10;
    ResourceUsage {
        utime_sec: (user_us / 1_000_000) as i64,
        utime_usec: (user_us % 1_000_000) as i64,
        stime_sec: (kernel_us / 1_000_000) as i64,
        stime_usec: (kernel_us % 1_000_000) as i64,
        ..Default::default()
    }
}

#[cfg(windows)]
mod win_job {
    use super::{
        filetime_to_u64, resource_usage_from_windows_times, FileTime,
        JobObjectExtendedLimitInformation, ResourceUsage,
    };
    use std::os::windows::io::AsRawHandle;

    const JOB_OBJECT_LIMIT_BREAKAWAY_OK: u32 = 0x0000_0800;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
    const THREAD_SUSPEND_RESUME: u32 = 0x0002;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ThreadEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_thread_id: u32,
        th32_owner_process_id: u32,
        tp_base_pri: i32,
        tp_delta_pri: i32,
        dw_flags: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(
            lp_job_attributes: *mut core::ffi::c_void,
            lp_name: *const u16,
        ) -> *mut core::ffi::c_void;
        fn SetInformationJobObject(
            h_job: *mut core::ffi::c_void,
            job_object_information_class: u32,
            lp_job_object_information: *const core::ffi::c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(
            h_job: *mut core::ffi::c_void,
            h_process: *mut core::ffi::c_void,
        ) -> i32;
        fn TerminateJobObject(h_job: *mut core::ffi::c_void, u_exit_code: u32) -> i32;
        fn GetProcessTimes(
            h_process: *mut core::ffi::c_void,
            lp_creation_time: *mut FileTime,
            lp_exit_time: *mut FileTime,
            lp_kernel_time: *mut FileTime,
            lp_user_time: *mut FileTime,
        ) -> i32;
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut core::ffi::c_void;
        fn Thread32First(h_snapshot: *mut core::ffi::c_void, lpte: *mut ThreadEntry32) -> i32;
        fn Thread32Next(h_snapshot: *mut core::ffi::c_void, lpte: *mut ThreadEntry32) -> i32;
        fn OpenThread(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_thread_id: u32,
        ) -> *mut core::ffi::c_void;
        fn ResumeThread(h_thread: *mut core::ffi::c_void) -> u32;
        fn CloseHandle(h_object: *mut core::ffi::c_void) -> i32;
    }

    pub(super) struct WindowsJobObject {
        handle: *mut core::ffi::c_void,
        assigned: bool,
    }

    impl WindowsJobObject {
        /// Creates an anonymous Win32 Job Object configured with
        /// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK`.
        pub(super) fn create() -> Option<Self> {
            let invalid = (-1isize) as *mut core::ffi::c_void;
            let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
            if handle.is_null() || handle == invalid {
                return None;
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    &info as *const JobObjectExtendedLimitInformation as *const core::ffi::c_void,
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return None;
            }
            Some(Self {
                handle,
                assigned: false,
            })
        }

        pub(super) fn assign(&mut self, child: &std::process::Child) -> bool {
            let ok = unsafe { AssignProcessToJobObject(self.handle, child.as_raw_handle()) != 0 };
            if ok {
                self.assigned = true;
            }
            ok
        }

        pub(super) fn terminate(&self, exit_code: u32) -> bool {
            if !self.assigned {
                return false;
            }
            unsafe { TerminateJobObject(self.handle, exit_code) != 0 }
        }
    }

    impl Drop for WindowsJobObject {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }

    fn resume_process_threads(pid: u32) -> std::io::Result<()> {
        let invalid = (-1isize) as *mut core::ffi::c_void;
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap.is_null() || snap == invalid {
            return Err(std::io::Error::last_os_error());
        }
        let mut entry = ThreadEntry32 {
            dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
            ..Default::default()
        };
        let mut resumed_any = false;
        let mut last_err = None;
        let mut has_entry = unsafe { Thread32First(snap, &mut entry) != 0 };
        while has_entry {
            if entry.th32_owner_process_id == pid {
                let h_thread =
                    unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32_thread_id) };
                if !h_thread.is_null() && h_thread != invalid {
                    let prev = unsafe { ResumeThread(h_thread) };
                    if prev != u32::MAX {
                        resumed_any = true;
                    } else {
                        last_err = Some(std::io::Error::last_os_error());
                    }
                    unsafe {
                        let _ = CloseHandle(h_thread);
                    }
                } else {
                    last_err = Some(std::io::Error::last_os_error());
                }
            }
            entry.dw_size = std::mem::size_of::<ThreadEntry32>() as u32;
            has_entry = unsafe { Thread32Next(snap, &mut entry) != 0 };
        }
        unsafe {
            let _ = CloseHandle(snap);
        }
        if resumed_any {
            Ok(())
        } else {
            Err(last_err.unwrap_or_else(|| {
                std::io::Error::other(format!("failed to resume suspended process {pid}"))
            }))
        }
    }

    /// Spawns `cmd` suspended, assigns the child to a fresh Win32 Job Object before it can
    /// execute any instructions or fork grandchildren, and then resumes its primary thread.
    pub(super) fn spawn_in_job(
        cmd: &mut std::process::Command,
    ) -> std::io::Result<(Option<WindowsJobObject>, std::process::Child)> {
        use std::os::windows::process::CommandExt;
        let Some(mut job) = WindowsJobObject::create() else {
            return Ok((None, cmd.spawn()?));
        };
        cmd.creation_flags(CREATE_SUSPENDED);
        let mut child = cmd.spawn()?;
        let assigned = job.assign(&child);
        if let Err(err) = resume_process_threads(child.id()) {
            terminate_child(assigned.then_some(&job), &mut child, 1);
            let _ = child.wait();
            return Err(err);
        }
        Ok((assigned.then_some(job), child))
    }

    pub(super) fn terminate_child(
        job: Option<&WindowsJobObject>,
        child: &mut std::process::Child,
        exit_code: u32,
    ) {
        if !job.is_some_and(|j| j.terminate(exit_code)) {
            let _ = child.kill();
        }
    }

    pub(super) fn query_process_usage(child: &std::process::Child) -> ResourceUsage {
        let mut creation = FileTime::default();
        let mut exit = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        let ok = unsafe {
            GetProcessTimes(
                child.as_raw_handle(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        if ok != 0 {
            resource_usage_from_windows_times(
                filetime_to_u64(kernel.dw_low_date_time, kernel.dw_high_date_time),
                filetime_to_u64(user.dw_low_date_time, user.dw_high_date_time),
            )
        } else {
            ResourceUsage::default()
        }
    }
}

/// Sends `sig` to the process group `pgid` (`kill(-pgid, sig)`).
pub fn signal_process_group(pgid: u32, sig: i32) {
    #[cfg(unix)]
    // SAFETY: plain kill(2).
    unsafe {
        kill(-(pgid as i32), sig);
    }
    #[cfg(not(unix))]
    let _ = (pgid, sig);
}

static WRAPPER_SIGNAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Records an incoming `SIGINT` / `SIGTERM` received by the standalone `process-wrapper` binary.
pub fn record_wrapper_signal(sig: i32) {
    let _ = WRAPPER_SIGNAL.compare_exchange(
        0,
        sig,
        std::sync::atomic::Ordering::SeqCst,
        std::sync::atomic::Ordering::SeqCst,
    );
}

pub fn take_wrapper_signal() -> i32 {
    WRAPPER_SIGNAL.swap(0, std::sync::atomic::Ordering::SeqCst)
}

pub use zel_util::cancel::{clear_global_cancel, global_cancel_requested, request_global_cancel};

/// True when `cancel` is set or the server-wide cancel ([`request_global_cancel`]) is in effect.
/// Every cancellation poll in the exec stack goes through this so that a `Cancel` RPC or a
/// preempted command reaches persistent workers and sandbox preparation even when the spawn has
/// no per-spawn [`CancelFlag`].
pub fn is_cancelled(cancel: Option<&CancelFlag>) -> bool {
    global_cancel_requested() || cancel.is_some_and(CancelFlag::is_cancelled)
}

/// Shared cancellation flag (compared by identity so options stay `PartialEq`).
#[derive(Debug, Clone, Default)]
pub struct CancelFlag(pub std::sync::Arc<std::sync::atomic::AtomicBool>);

impl CancelFlag {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl PartialEq for CancelFlag {
    fn eq(&self, o: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &o.0)
    }
}

/// Live output chunk callback invoked while the wrapped process writes to stdout/stderr.
#[derive(Clone)]
pub struct StreamOutCallback(pub crate::StreamOutHook);

impl std::fmt::Debug for StreamOutCallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StreamOutCallback(..)")
    }
}

impl PartialEq for StreamOutCallback {
    fn eq(&self, o: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &o.0)
    }
}

/// Parsed `process-wrapper` command line (`struct Options` in `process-wrapper-options.h`).
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessWrapperOptions {
    pub graceful_sigterm: bool,
    pub timeout_secs: f64,
    pub kill_delay_secs: f64,
    pub stdout_path: Option<String>,
    pub stderr_path: Option<String>,
    pub stats_path: Option<String>,
    pub debug: bool,
    pub args: Vec<String>,
    /// When set to true while the command runs, its process group is killed (dynamic execution
    /// cancels the losing branch, the equivalent of Bazel interrupting the spawn thread).
    pub cancel: Option<CancelFlag>,
    /// On cancellation, send `SIGTERM` first (then escalate to `SIGKILL` after `kill_delay_secs`)
    /// without installing a process-wide `SIGTERM` signal handler. Used when launching an external
    /// `linux-sandbox` / `process-wrapper` child so it can reap its own child session cleanly.
    pub cancel_with_sigterm: bool,
    /// Close child stdin (`/dev/null`) instead of inheriting the parent's stdin (`LocalSpawnRunner`).
    pub close_stdin: bool,
    /// Optional live output sink receiving stdout/stderr chunks while the child is running.
    pub stream_out: Option<StreamOutCallback>,
}

impl Default for ProcessWrapperOptions {
    fn default() -> Self {
        Self {
            graceful_sigterm: false,
            timeout_secs: 0.0,
            kill_delay_secs: 0.0,
            stdout_path: None,
            stderr_path: None,
            stats_path: None,
            debug: false,
            args: Vec::new(),
            cancel: None,
            cancel_with_sigterm: false,
            close_stdin: false,
            stream_out: None,
        }
    }
}

/// The usage text printed by `Usage()` after the error message.
pub fn usage_text(program: &str, error: &str) -> String {
    format!(
        "{error}\n\nUsage: {program} -- command arg1 @args\n\nPossible arguments:\n  \
         -g/--graceful_sigterm  propagate SIGTERM to the subprocess and delay the corresponding SIGKILL until --kill_delay has passed\n  \
         -t/--timeout <timeout>  timeout after which the child process will be terminated with SIGTERM\n  \
         -k/--kill_delay <timeout>  in case timeout occurs, how long to wait before killing the child with SIGKILL\n  \
         -o/--stdout <file>  redirect stdout to a file\n  \
         -e/--stderr <file>  redirect stderr to a file\n  \
         -s/--stats <file>  if set, write stats in protobuf format to a file\n  \
         -d/--debug  if set, debug info will be printed\n  \
         --  command to run inside sandbox, followed by arguments\n"
    )
}

/// `sscanf(optarg, "%lf", &x) == 1` semantics: a leading floating point number; trailing garbage
/// is ignored.
fn scan_double(s: &str) -> Option<f64> {
    extern "C" {
        fn strtod(s: *const std::ffi::c_char, end: *mut *mut std::ffi::c_char) -> f64;
    }
    let c = std::ffi::CString::new(s).ok()?;
    let mut end = std::ptr::null_mut();
    // SAFETY: `strtod` reads a NUL-terminated `CString` and writes a pointer into `end`, a live local.
    let value = unsafe { strtod(c.as_ptr(), &mut end) };
    (end != c.as_ptr().cast_mut()).then_some(value)
}

fn duration_from_secs(secs: f64) -> Duration {
    if secs.is_nan() || secs <= 0.0 {
        Duration::ZERO
    } else {
        Duration::try_from_secs_f64(secs).unwrap_or(Duration::MAX)
    }
}

/// Parses `argv[1..]` like `ParseCommandLine`/`ParseOptions`. Errors are the full `Usage()` text
/// (without the program-specific prefix handling).
pub fn parse_args(program: &str, args: &[String]) -> Result<ProcessWrapperOptions, String> {
    let mut opt = ProcessWrapperOptions::default();
    let mut i = 0;
    // getopt "+" => stop at the first non-option; "--" terminates options.
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if !a.starts_with('-') || a == "-" {
            break;
        }
        let mut short = "";
        let mut long_option = None;
        if let Some(long) = a.strip_prefix("--") {
            let (name, val) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (long, None),
            };
            let options = [
                ("graceful_sigterm", 'g'),
                ("timeout", 't'),
                ("kill_delay", 'k'),
                ("stdout", 'o'),
                ("stderr", 'e'),
                ("stats", 's'),
                ("debug", 'd'),
            ];
            let exact = options.iter().find(|(n, _)| *n == name);
            let mut matching = options.iter().filter(|(n, _)| n.starts_with(name));
            let selected = exact.or_else(|| {
                let first = matching.next()?;
                matching.next().is_none().then_some(first)
            });
            let c = selected.map(|(_, c)| *c).ok_or_else(|| {
                usage_text(program, &format!("Unrecognized argument: -? ({})", i + 1))
            })?;
            if matches!(c, 'g' | 'd') && val.is_some() {
                return Err(usage_text(
                    program,
                    &format!("Unrecognized argument: -? ({})", i + 1),
                ));
            }
            long_option = Some((c, val));
        } else {
            short = &a[1..];
        }
        while long_option.is_some() || !short.is_empty() {
            let (c, inline) = if let Some(option) = long_option.take() {
                option
            } else {
                let c = short.chars().next().unwrap();
                short = &short[c.len_utf8()..];
                if matches!(c, 't' | 'k' | 'o' | 'e' | 's') && !short.is_empty() {
                    let value = short.to_string();
                    short = "";
                    (c, Some(value))
                } else {
                    (c, None)
                }
            };
            let takes_arg = matches!(c, 't' | 'k' | 'o' | 'e' | 's');
            let known = takes_arg || matches!(c, 'g' | 'd');
            if !known {
                return Err(usage_text(
                    program,
                    &format!("Unrecognized argument: -{c} ({})", i + 1),
                ));
            }
            let mut value = None;
            if takes_arg {
                value = match inline {
                    Some(v) => Some(v),
                    None => {
                        i += 1;
                        match args.get(i) {
                            Some(v) => Some(v.clone()),
                            None => {
                                return Err(usage_text(
                                    program,
                                    &format!("Flag -{c} requires an argument"),
                                ))
                            }
                        }
                    }
                };
            }
            match c {
                'g' => opt.graceful_sigterm = true,
                'd' => opt.debug = true,
                't' => {
                    let v = value.unwrap();
                    opt.timeout_secs = scan_double(&v).ok_or_else(|| {
                        usage_text(program, &format!("Invalid timeout (-t) value: {v}"))
                    })?;
                }
                'k' => {
                    let v = value.unwrap();
                    opt.kill_delay_secs = scan_double(&v).ok_or_else(|| {
                        usage_text(program, &format!("Invalid kill delay (-k) value: {v}"))
                    })?;
                }
                'o' => {
                    if opt.stdout_path.as_deref().is_some_and(|s| !s.is_empty()) {
                        return Err(usage_text(
                            program,
                            "Cannot redirect stdout (-o) to more than one destination.",
                        ));
                    }
                    opt.stdout_path = value.filter(|v| !v.is_empty());
                }
                'e' => {
                    if opt.stderr_path.as_deref().is_some_and(|s| !s.is_empty()) {
                        return Err(usage_text(
                            program,
                            "Cannot redirect stderr (-e) to more than one destination.",
                        ));
                    }
                    opt.stderr_path = value.filter(|v| !v.is_empty());
                }
                's' => {
                    if opt.stats_path.as_deref().is_some_and(|s| !s.is_empty()) {
                        return Err(usage_text(
                            program,
                            "Cannot write stats (-s) to more than one destination.",
                        ));
                    }
                    opt.stats_path = value.filter(|v| !v.is_empty());
                }
                _ => unreachable!(),
            }
        }
        i += 1;
    }
    opt.args = args[i.min(args.len())..].to_vec();
    if opt.args.is_empty() {
        return Err(usage_text(program, "No command specified."));
    }
    Ok(opt)
}

/// `ProcessWrapper.CommandLineBuilder`: `[wrapper, --timeout=N, --kill_delay=N, --stdout=P,
/// --stderr=P, --stats=P, --graceful_sigterm, args...]` (durations are whole seconds, like
/// `Duration.toSeconds()`).
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct CommandLineBuilder {
    pub wrapper: String,
    pub args: Vec<String>,
    pub timeout: Option<Duration>,
    pub kill_delay: Option<Duration>,
    pub stdout_path: Option<String>,
    pub stderr_path: Option<String>,
    pub stats_path: Option<String>,
    pub graceful_sigterm: bool,
}

impl CommandLineBuilder {
    pub fn build(&self) -> Vec<String> {
        let mut c = vec![self.wrapper.clone()];
        if let Some(t) = self.timeout {
            c.push(format!("--timeout={}", t.as_secs()));
        }
        if let Some(k) = self.kill_delay {
            c.push(format!("--kill_delay={}", k.as_secs()));
        }
        if let Some(p) = &self.stdout_path {
            c.push(format!("--stdout={p}"));
        }
        if let Some(p) = &self.stderr_path {
            c.push(format!("--stderr={p}"));
        }
        if let Some(p) = &self.stats_path {
            c.push(format!("--stats={p}"));
        }
        if self.graceful_sigterm {
            c.push("--graceful_sigterm".to_string());
        }
        c.extend(self.args.iter().cloned());
        c
    }
}

/// `tools::protos::ResourceUsage` of the wrapped child.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResourceUsage {
    pub utime_sec: i64,
    pub utime_usec: i64,
    pub stime_sec: i64,
    pub stime_usec: i64,
    pub maxrss: i64,
    pub ixrss: i64,
    pub idrss: i64,
    pub isrss: i64,
    pub minflt: i64,
    pub majflt: i64,
    pub nswap: i64,
    pub inblock: i64,
    pub oublock: i64,
    pub msgsnd: i64,
    pub msgrcv: i64,
    pub nsignals: i64,
    pub nvcsw: i64,
    pub nivcsw: i64,
}

impl ResourceUsage {
    #[cfg(unix)]
    #[allow(clippy::unnecessary_cast)]
    fn from_rusage(r: &Rusage) -> Self {
        Self {
            utime_sec: r.ru_utime.tv_sec,
            utime_usec: r.ru_utime.tv_usec as i64,
            stime_sec: r.ru_stime.tv_sec,
            stime_usec: r.ru_stime.tv_usec as i64,
            maxrss: r.ru_maxrss,
            ixrss: r.ru_ixrss,
            idrss: r.ru_idrss,
            isrss: r.ru_isrss,
            minflt: r.ru_minflt,
            majflt: r.ru_majflt,
            nswap: r.ru_nswap,
            inblock: r.ru_inblock,
            oublock: r.ru_oublock,
            msgsnd: r.ru_msgsnd,
            msgrcv: r.ru_msgrcv,
            nsignals: r.ru_nsignals,
            nvcsw: r.ru_nvcsw,
            nivcsw: r.ru_nivcsw,
        }
    }

    fn normalize_timeval(sec: i64, usec: i64) -> Duration {
        let total_us = (sec as i128)
            .saturating_mul(1_000_000)
            .saturating_add(usec as i128);
        if total_us <= 0 {
            return Duration::ZERO;
        }
        let secs = u64::try_from(total_us / 1_000_000).unwrap_or(u64::MAX);
        let nanos = ((total_us % 1_000_000) as u32) * 1000;
        Duration::new(secs, nanos)
    }

    pub fn user_time(&self) -> Duration {
        Self::normalize_timeval(self.utime_sec, self.utime_usec)
    }
    pub fn system_time(&self) -> Duration {
        Self::normalize_timeval(self.stime_sec, self.stime_usec)
    }

    /// Serialized `ExecutionStatistics { resource_usage = 1 }` (proto3: zero fields omitted).
    pub fn encode_execution_statistics(&self) -> Vec<u8> {
        use zel_proto::wire;
        let mut ru = Vec::new();
        let fields = [
            self.utime_sec,
            self.utime_usec,
            self.stime_sec,
            self.stime_usec,
            self.maxrss,
            self.ixrss,
            self.idrss,
            self.isrss,
            self.minflt,
            self.majflt,
            self.nswap,
            self.inblock,
            self.oublock,
            self.msgsnd,
            self.msgrcv,
            self.nsignals,
            self.nvcsw,
            self.nivcsw,
        ];
        for (i, v) in fields.iter().enumerate() {
            wire::encode_int64(i as u32 + 1, *v, &mut ru);
        }
        let mut out = Vec::new();
        wire::encode_bytes_always(1, &ru, &mut out);
        out
    }

    pub fn decode_execution_statistics(buf: &[u8]) -> Result<Self, zel_proto::DecodeError> {
        use zel_proto::wire;
        let mut pos = 0;
        let mut res = Self::default();
        while pos < buf.len() {
            let (f, w) = wire::decode_tag(buf, &mut pos)?;
            if f == 1 && w == wire::WIRE_TYPE_LENGTH_DELIMITED {
                let sub = wire::decode_bytes(buf, &mut pos)?;
                let mut p = 0;
                while p < sub.len() {
                    let (f2, w2) = wire::decode_tag(sub, &mut p)?;
                    if w2 == wire::WIRE_TYPE_VARINT {
                        let v = wire::decode_varint(sub, &mut p)? as i64;
                        match f2 {
                            1 => res.utime_sec = v,
                            2 => res.utime_usec = v,
                            3 => res.stime_sec = v,
                            4 => res.stime_usec = v,
                            5 => res.maxrss = v,
                            6 => res.ixrss = v,
                            7 => res.idrss = v,
                            8 => res.isrss = v,
                            9 => res.minflt = v,
                            10 => res.majflt = v,
                            11 => res.nswap = v,
                            12 => res.inblock = v,
                            13 => res.oublock = v,
                            14 => res.msgsnd = v,
                            15 => res.msgrcv = v,
                            16 => res.nsignals = v,
                            17 => res.nvcsw = v,
                            18 => res.nivcsw = v,
                            _ => {}
                        }
                    } else {
                        wire::skip_field(w2, sub, &mut p)?;
                    }
                }
            } else {
                wire::skip_field(w, buf, &mut pos)?;
            }
        }
        Ok(res)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Termination {
    Exited(i32),
    Signaled(i32),
}

impl Termination {
    /// Exit code as a shell / Bazel's `TerminationStatus.getRawExitCode` would see it.
    pub fn exit_code(self) -> i32 {
        match self {
            Termination::Exited(c) => c,
            Termination::Signaled(s) => 128 + s,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WrapperOutcome {
    pub termination: Termination,
    pub timed_out: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub usage: Option<ResourceUsage>,
    pub wall: Duration,
    /// The command was killed because `ProcessWrapperOptions::cancel` was raised.
    pub cancelled: bool,
}

/// Normalizes `-o` / `-e` redirect targets (`Redirect` in `process-wrapper-legacy.cc`):
/// empty `""` and `"-"` mean "do not redirect".
pub fn effective_redirect_path(path: Option<&str>) -> Option<&str> {
    path.filter(|p| !p.is_empty() && *p != "-")
}

/// Opens a `-o` / `-e` redirect destination (`O_WRONLY | O_CREAT | O_TRUNC`, mode `0666` before
/// umask), without `O_APPEND` or `ftruncate` so character devices such as `/dev/null` succeed.
pub fn open_redirect(path: &str) -> std::io::Result<std::fs::File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
}

#[cfg(target_os = "linux")]
fn linux_reparented_children() -> Vec<i32> {
    let raw = std::fs::read_to_string("/proc/thread-self/children")
        .or_else(|_| {
            // SAFETY: `getpid` has no preconditions.
            std::fs::read_to_string(format!("/proc/self/task/{}/children", unsafe { getpid() }))
        })
        .unwrap_or_default();
    raw.split_whitespace()
        .filter_map(|tok| tok.parse::<i32>().ok())
        .filter(|&pid| pid > 0)
        .collect()
}

/// Sends `sig` to `-pgid` and (when this process is a Linux subreaper) to any reparented
/// descendants recorded in `/proc/thread-self/children`.
#[cfg(unix)]
fn kill_everything_once(pgid: u32, sig: i32, include_subreaper_children: bool) {
    signal_process_group(pgid, sig);
    #[cfg(target_os = "linux")]
    if include_subreaper_children {
        for _ in 0..3 {
            let children = linux_reparented_children();
            if children.is_empty() {
                break;
            }
            for child_pid in children {
                // SAFETY: `kill` takes plain integers and no pointers.
                unsafe {
                    let _ = kill(-child_pid, sig);
                    let _ = kill(child_pid, sig);
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = include_subreaper_children;
}

/// macOS `KERN_PROC_PGRP` sweep (`KillEverything` on Darwin while the leader pins `pgid`).
#[cfg(target_os = "macos")]
fn darwin_kill_pgrp_members(pgid: i32, sig: i32) {
    signal_process_group(pgid as u32, sig);
}

static STANDALONE_WRAPPER_SIG: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

#[cfg(unix)]
extern "C" fn on_wrapper_signal(sig: i32) {
    STANDALONE_WRAPPER_SIG.store(sig, std::sync::atomic::Ordering::SeqCst);
}

/// Runs `process-wrapper` as a standalone supervisor process (`zel-process-wrapper` binary):
/// inherits live unbuffered stdout/stderr when unredirected, installs `SIGALRM`/`SIGTERM`/`SIGINT`
/// forwarding, enables `PR_SET_CHILD_SUBREAPER` on Linux to catch double-forked descendants, and
/// returns `(termination, wrapper_signal)` so `main` can re-raise the signal if needed.
pub fn run_standalone(opt: &ProcessWrapperOptions) -> std::io::Result<(Termination, Option<i32>)> {
    STANDALONE_WRAPPER_SIG.store(0, std::sync::atomic::Ordering::SeqCst);

    #[cfg(unix)]
    // SAFETY: `signal` installs our own `extern "C"` handlers; plain integers and function addresses.
    unsafe {
        let _ = signal(SIGALRM, on_wrapper_signal as *const () as usize);
        let _ = signal(SIGTERM, on_wrapper_signal as *const () as usize);
        let _ = signal(SIGINT, on_wrapper_signal as *const () as usize);
    }

    #[cfg(target_os = "linux")]
    // SAFETY: `prctl(PR_SET_CHILD_SUBREAPER)` takes only integers.
    unsafe {
        const PR_SET_CHILD_SUBREAPER: i32 = 36;
        let _ = prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }

    let mut cmd = build_wrapped_command(&opt.args);
    cmd.stdin(Stdio::inherit());
    match effective_redirect_path(opt.stdout_path.as_deref()) {
        Some(p) => {
            cmd.stdout(Stdio::from(open_redirect(p)?));
        }
        None => {
            cmd.stdout(Stdio::inherit());
        }
    }
    match effective_redirect_path(opt.stderr_path.as_deref()) {
        Some(p) => {
            cmd.stderr(Stdio::from(open_redirect(p)?));
        }
        None => {
            cmd.stderr(Stdio::inherit());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: The `pre_exec` closure runs between fork and exec and only calls async-signal-safe functions (`sigaction`/`sigprocmask`/`setsid`).
        unsafe {
            cmd.pre_exec(|| {
                reset_child_signals_and_mask();
                if setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                umask(0o022);
                Ok(())
            });
        }
    }

    let started = Instant::now();
    #[cfg(windows)]
    let (mut win_job, mut child) = win_job::spawn_in_job(&mut cmd)?;
    #[cfg(not(windows))]
    #[cfg_attr(unix, allow(unused_mut))]
    let mut child = cmd.spawn()?;
    let pid = child.id() as i32;
    #[cfg(target_os = "macos")]
    let mut exit_watcher = darwin_watch_child(pid)?;
    let timeout = (opt.timeout_secs > 0.0).then(|| duration_from_secs(opt.timeout_secs));
    let kill_delay = duration_from_secs(opt.kill_delay_secs);
    let mut term_sent: Option<Instant> = None;
    let mut killed = false;
    let mut wrapper_sig: Option<i32> = None;

    #[cfg(unix)]
    let (termination, usage) = {
        let mut status: i32 = 0;
        let mut ru = Rusage::default();
        loop {
            #[cfg(target_os = "macos")]
            if darwin_child_exited(&mut exit_watcher, pid, Duration::from_micros(500))? {
                break;
            }
            #[cfg(not(target_os = "macos"))]
            {
                // SAFETY: `wait4` writes into the live locals `status` and `ru`, which match the C layouts.
                let r = unsafe { wait4(pid, &mut status, WNOHANG, &mut ru) };
                if r == pid {
                    break;
                }
                if r < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(e);
                }
            }
            let got_sig = STANDALONE_WRAPPER_SIG.swap(0, std::sync::atomic::Ordering::SeqCst);
            if got_sig != 0 {
                wrapper_sig = Some(got_sig);
                let graceful = got_sig == SIGALRM || (got_sig == SIGTERM && opt.graceful_sigterm);
                if graceful {
                    if term_sent.is_none() {
                        kill_everything_once(pid as u32, SIGTERM, true);
                        term_sent = Some(Instant::now());
                    }
                } else if !killed {
                    kill_everything_once(pid as u32, SIGKILL, true);
                    killed = true;
                }
            }
            if let Some(t) = timeout {
                if wrapper_sig.is_none() && started.elapsed() >= t {
                    wrapper_sig = Some(SIGALRM);
                    if term_sent.is_none() {
                        kill_everything_once(pid as u32, SIGTERM, true);
                        term_sent = Some(Instant::now());
                    }
                }
            }
            if let Some(at) = term_sent {
                if !killed && at.elapsed() >= kill_delay {
                    kill_everything_once(pid as u32, SIGKILL, true);
                    killed = true;
                }
            }
            #[cfg(not(target_os = "macos"))]
            std::thread::sleep(Duration::from_micros(500));
        }
        #[cfg(target_os = "macos")]
        {
            darwin_kill_pgrp_members(pid, SIGKILL);
            darwin_reap_group(pid, &mut status, &mut ru)?;
        }
        let usage = ResourceUsage::from_rusage(&ru);
        if let Some(p) = opt.stats_path.as_deref().filter(|s| !s.is_empty()) {
            std::fs::write(p, usage.encode_execution_statistics())?;
        }
        #[cfg(not(target_os = "macos"))]
        {
            kill_everything_once(pid as u32, SIGKILL, true);
            // Reap any reparented grandchildren adopted via PR_SET_CHILD_SUBREAPER.
            loop {
                let mut sub_status: i32 = 0;
                let mut sub_ru = Rusage::default();
                // SAFETY: `wait4` writes into the live locals `sub_status` and `sub_ru`, which match the C layouts.
                let r = unsafe { wait4(-1, &mut sub_status, 0, &mut sub_ru) };
                if r < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                kill_everything_once(pid as u32, SIGKILL, true);
            }
        }
        let termination = if status & 0x7f == 0 {
            Termination::Exited((status >> 8) & 0xff)
        } else {
            Termination::Signaled(status & 0x7f)
        };
        (termination, usage)
    };
    #[cfg(windows)]
    let (termination, usage) = {
        let _ = (pid, &mut term_sent, kill_delay);
        let st = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            let got_sig = STANDALONE_WRAPPER_SIG.swap(0, std::sync::atomic::Ordering::SeqCst);
            if got_sig != 0 {
                wrapper_sig = Some(got_sig);
                if !killed {
                    win_job::terminate_child(win_job.as_ref(), &mut child, 1);
                    killed = true;
                }
            }
            if let Some(t) = timeout {
                if wrapper_sig.is_none() && started.elapsed() >= t {
                    wrapper_sig = Some(SIGALRM);
                    win_job::terminate_child(win_job.as_ref(), &mut child, 1);
                    killed = true;
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        let usage = win_job::query_process_usage(&child);
        if let Some(p) = opt.stats_path.as_deref().filter(|s| !s.is_empty()) {
            std::fs::write(p, usage.encode_execution_statistics())?;
        }
        // Kill any surviving descendants in the job object before returning.
        if let Some(job) = win_job.take() {
            let _ = job.terminate(0);
            drop(job);
        }
        let termination = if wrapper_sig == Some(SIGALRM) {
            Termination::Signaled(SIGALRM)
        } else {
            Termination::Exited(st.code().unwrap_or(1))
        };
        (termination, usage)
    };
    #[cfg(all(not(unix), not(windows)))]
    let (termination, usage) = {
        let _ = (pid, &mut term_sent, kill_delay);
        let st = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if let Some(t) = timeout {
                if wrapper_sig.is_none() && started.elapsed() >= t {
                    wrapper_sig = Some(SIGALRM);
                    let _ = child.kill();
                    killed = true;
                }
            }
            let _ = killed;
            std::thread::sleep(Duration::from_millis(1));
        };
        let usage = ResourceUsage::default();
        if let Some(p) = opt.stats_path.as_deref().filter(|s| !s.is_empty()) {
            std::fs::write(p, usage.encode_execution_statistics())?;
        }
        (Termination::Exited(st.code().unwrap_or(1)), usage)
    };
    let _ = usage;
    drop(child);
    Ok((termination, wrapper_sig))
}

/// Entry point for the `process-wrapper` standalone binary and multi-call `zel` dispatch.
pub fn main_entry(argv: &[String]) -> ! {
    let program = argv
        .first()
        .cloned()
        .unwrap_or_else(|| "process-wrapper".to_string());
    let args = argv.get(1..).unwrap_or(&[]);
    let opt = match parse_args(&program, args) {
        Ok(o) => o,
        Err(msg) => {
            eprint!("{msg}");
            std::process::exit(1);
        }
    };
    let (termination, wrapper_sig) = match run_standalone(&opt) {
        Ok(res) => res,
        Err(e) => {
            eprintln!("process-wrapper: execvp({}, ...): {e}", opt.args[0]);
            std::process::exit(1);
        }
    };
    if let Some(sig) = wrapper_sig {
        #[cfg(unix)]
        // SAFETY: `sig` is a valid signal number and we exit right after.
        unsafe {
            reraise_signal_to_self(sig);
        }
        std::process::exit(128 + sig);
    }
    match termination {
        Termination::Signaled(sig) => {
            #[cfg(unix)]
            // SAFETY: `sig` is a valid signal number and we exit right after.
            unsafe {
                reraise_signal_to_self(sig);
            }
            std::process::exit(128 + sig);
        }
        Termination::Exited(c) => std::process::exit(c),
    }
}

/// Normalizes `argv[0]` for Windows `CreateProcessW`, matching Bazel's
/// `WindowsSubprocessFactory.processArgv0` and `AsExecutablePathForCreateProcess`: any executable
/// path containing `'/'` or `'\\'` has `'/'` converted to `'\\'` so Windows command-line parsers
/// such as `cmd.exe` do not treat `'/'` segments in their own `argv[0]` as switches.
pub fn normalize_windows_argv0(argv0: &str) -> String {
    if argv0.contains('/') || argv0.contains('\\') {
        argv0.replace('/', "\\")
    } else {
        argv0.to_string()
    }
}

fn build_wrapped_command(args: &[String]) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let prog = normalize_windows_argv0(&args[0]);
        let mut c = Command::new(&prog);
        // `WindowsSubprocessFactory.escapeArgvRest`: when `argv0.equals("cmd.exe")`, pass
        // remaining arguments verbatim without `CommandLineToArgvW` backslash-quote escaping.
        if prog == "cmd.exe" {
            for arg in &args[1..] {
                c.raw_arg(arg);
            }
        } else {
            c.args(&args[1..]);
        }
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new(&args[0]);
        c.args(&args[1..]);
        c
    }
}

/// Runs the wrapped command (`LegacyProcessWrapper::RunCommand`).
///
/// `env`: when `Some`, the child environment is cleared and replaced by it. `cwd`: working
/// directory. Output is captured unless the options redirect it to files.
/// Marker payload on an `io::Error` returned by [`run`] when the wrapper subprocess itself could
/// not be started (as opposed to errors raised while it was running).
#[derive(Debug)]
pub struct StartFailure(String);

impl std::fmt::Display for StartFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StartFailure {}

fn tag_start_failure(e: std::io::Error) -> std::io::Error {
    let kind = e.kind();
    std::io::Error::new(kind, StartFailure(e.to_string()))
}

/// True when `e` came from the subprocess failing to start in [`run`].
pub fn is_start_failure(e: &std::io::Error) -> bool {
    e.get_ref().is_some_and(<dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<StartFailure>)
}

/// Pid, stdout/stderr read ends, and the `Command` child when that path was used.
#[cfg(unix)]
type SpawnedChild = (
    i32,
    Option<Box<dyn Read + Send>>,
    Option<Box<dyn Read + Send>>,
    Option<std::process::Child>,
);

pub fn run(
    opt: &ProcessWrapperOptions,
    env: Option<&std::collections::BTreeMap<String, String>>,
    cwd: Option<&str>,
) -> std::io::Result<WrapperOutcome> {
    if global_cancel_requested() {
        return Err(crate::cancelled_error());
    }
    let started = Instant::now();
    let stdout_redir = effective_redirect_path(opt.stdout_path.as_deref());
    let stderr_redir = effective_redirect_path(opt.stderr_path.as_deref());
    let capture_out = stdout_redir.is_none();
    let capture_err = stderr_redir.is_none();
    let stdout_file = stdout_redir.map(open_redirect).transpose()?;
    let stderr_file = stderr_redir.map(open_redirect).transpose()?;

    // Unix: `posix_spawn` when the child set-up can be expressed as spawn attributes (see
    // `spawn`); otherwise, and on other platforms, `Command`.
    #[cfg(unix)]
    let fast = spawn::spawn_session_leader(
        &opt.args,
        env,
        cwd,
        opt.close_stdin,
        stdout_file
            .as_ref()
            .map_or(spawn::Output::Pipe, spawn::Output::File),
        stderr_file
            .as_ref()
            .map_or(spawn::Output::Pipe, spawn::Output::File),
    )
    .map_err(tag_start_failure)?;
    #[cfg(not(unix))]
    let fast: Option<()> = None;

    let mut cmd = build_wrapped_command(&opt.args);
    if fast.is_none() {
        if let Some(d) = cwd {
            cmd.current_dir(d);
        }
        if let Some(e) = env {
            cmd.env_clear().envs(e);
        }
        if opt.close_stdin {
            cmd.stdin(Stdio::null());
        } else {
            cmd.stdin(Stdio::inherit());
        }
        match stdout_file {
            Some(f) => {
                cmd.stdout(Stdio::from(f));
            }
            None => {
                cmd.stdout(Stdio::piped());
            }
        }
        match stderr_file {
            Some(f) => {
                cmd.stderr(Stdio::from(f));
            }
            None => {
                cmd.stderr(Stdio::piped());
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: reset_child_signals_and_mask, setsid, and umask are async-signal-safe.
            unsafe {
                cmd.pre_exec(|| {
                    reset_child_signals_and_mask();
                    if setsid() < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    umask(0o022);
                    Ok(())
                });
            }
        }
    }
    #[cfg(windows)]
    let (mut win_job, mut child) = win_job::spawn_in_job(&mut cmd).map_err(tag_start_failure)?;
    #[cfg(all(unix, not(windows)))]
    let (pid, mut child_out, mut child_err, _child): SpawnedChild = match fast {
        Some(sp) => (
            sp.pid,
            sp.stdout.map(|p| Box::new(p) as Box<dyn Read + Send>),
            sp.stderr.map(|p| Box::new(p) as Box<dyn Read + Send>),
            None,
        ),
        None => {
            let mut c = cmd.spawn().map_err(tag_start_failure)?;
            (
                c.id() as i32,
                c.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
                c.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
                Some(c),
            )
        }
    };
    #[cfg(all(not(unix), not(windows)))]
    let mut child = cmd.spawn().map_err(tag_start_failure)?;
    #[cfg(windows)]
    let pid = child.id() as i32;
    #[cfg(all(not(unix), not(windows)))]
    let pid = child.id() as i32;
    #[cfg(target_os = "macos")]
    let mut exit_watcher = darwin_watch_child(pid)?;
    #[cfg(target_os = "linux")]
    let pidfd = PidFd::open(pid);
    #[cfg(unix)]
    let readers_src = [child_out.take(), child_err.take()];
    #[cfg(not(unix))]
    let readers_src = [
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    ];
    let readers: Vec<std::thread::JoinHandle<Vec<u8>>> = {
        let mut v = Vec::new();
        for src in readers_src {
            let Some(mut p) = src else { continue };
            let stream_cb = opt.stream_out.clone();
            v.push(std::thread::spawn(move || {
                let mut b = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n) = p.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    b.extend_from_slice(&chunk[..n]);
                    if let Some(cb) = &stream_cb {
                        (cb.0)(&chunk[..n]);
                    }
                }
                b
            }));
        }
        v
    };

    let timeout = (opt.timeout_secs > 0.0).then(|| duration_from_secs(opt.timeout_secs));
    let kill_delay = duration_from_secs(opt.kill_delay_secs);
    let mut term_sent: Option<Instant> = None;
    let mut killed = false;
    let mut timed_out = false;
    let mut cancelled = false;
    #[cfg(unix)]
    let (termination, usage) = {
        let _sigterm_guard = SigtermGuard::install(opt.graceful_sigterm);
        let mut forwarded_sigterm = false;
        let mut status: i32 = 0;
        let mut ru = Rusage::default();
        loop {
            #[cfg(target_os = "macos")]
            if darwin_child_exited(
                &mut exit_watcher,
                pid,
                wait_slice(started, timeout, timed_out, term_sent, kill_delay, killed),
            )? {
                break;
            }
            #[cfg(not(target_os = "macos"))]
            {
                // SAFETY: valid pointers to locals.
                let r = unsafe { wait4(pid, &mut status, WNOHANG, &mut ru) };
                if r == pid {
                    break;
                }
                if r < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(e);
                }
            }
            if opt.graceful_sigterm
                && !forwarded_sigterm
                && GOT_SIGTERM.load(std::sync::atomic::Ordering::SeqCst)
            {
                forwarded_sigterm = true;
                signal_process_group(pid as u32, SIGTERM);
                if term_sent.is_none() {
                    term_sent = Some(Instant::now());
                }
            }
            if let Some(t) = timeout {
                if !timed_out && started.elapsed() >= t {
                    timed_out = true;
                    // SIGALRM => OnGracefulSignal => KillEverything(pid, graceful=true, delay).
                    signal_process_group(pid as u32, SIGTERM);
                    if term_sent.is_none() {
                        term_sent = Some(Instant::now());
                    }
                }
            }
            let ext_sig = WRAPPER_SIGNAL.load(std::sync::atomic::Ordering::SeqCst);
            let cancel_now = global_cancel_requested()
                || opt.cancel.as_ref().is_some_and(CancelFlag::is_cancelled)
                || ext_sig != 0;
            if !killed && cancel_now {
                if ext_sig == 0 {
                    cancelled = true;
                }
                if opt.graceful_sigterm || opt.cancel_with_sigterm {
                    if opt.graceful_sigterm {
                        forwarded_sigterm = true;
                    }
                    if term_sent.is_none() {
                        signal_process_group(pid as u32, SIGTERM);
                        term_sent = Some(Instant::now());
                    }
                } else {
                    signal_process_group(pid as u32, SIGKILL);
                    killed = true;
                }
            }
            if let Some(at) = term_sent {
                if !killed && at.elapsed() >= kill_delay {
                    signal_process_group(pid as u32, SIGKILL);
                    killed = true;
                }
            }
            #[cfg(target_os = "linux")]
            pidfd.wait(wait_slice(
                started, timeout, timed_out, term_sent, kill_delay, killed,
            ));
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            std::thread::sleep(Duration::from_micros(500));
        }
        #[cfg(target_os = "macos")]
        {
            darwin_kill_pgrp_members(pid, SIGKILL);
            darwin_reap_group(pid, &mut status, &mut ru)?;
        }
        let usage = ResourceUsage::from_rusage(&ru);
        if let Some(p) = opt.stats_path.as_deref().filter(|s| !s.is_empty()) {
            std::fs::write(p, usage.encode_execution_statistics())?;
        }
        // The child is done for, but may have grandchildren that we still have to kill.
        #[cfg(not(target_os = "macos"))]
        signal_process_group(pid as u32, SIGKILL);
        let received_sig = take_wrapper_signal();
        // Decode the wait status (WIFEXITED / WTERMSIG).
        let termination = if timed_out {
            Termination::Signaled(SIGALRM)
        } else if received_sig != 0 {
            Termination::Signaled(received_sig)
        } else if forwarded_sigterm {
            Termination::Signaled(SIGTERM)
        } else if status & 0x7f == 0 {
            Termination::Exited((status >> 8) & 0xff)
        } else {
            Termination::Signaled(status & 0x7f)
        };
        (termination, usage)
    };
    #[cfg(windows)]
    let (termination, usage) = {
        let _ = (pid, &mut term_sent, kill_delay);
        let exit_status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if let Some(t) = timeout {
                if !timed_out && started.elapsed() >= t {
                    timed_out = true;
                    win_job::terminate_child(win_job.as_ref(), &mut child, 1);
                    killed = true;
                }
            }
            let ext_sig = WRAPPER_SIGNAL.load(std::sync::atomic::Ordering::SeqCst);
            let cancel_now = global_cancel_requested()
                || opt.cancel.as_ref().is_some_and(|c| c.is_cancelled())
                || ext_sig != 0;
            if !killed && cancel_now {
                if ext_sig == 0 {
                    cancelled = true;
                }
                win_job::terminate_child(win_job.as_ref(), &mut child, 1);
                killed = true;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        let usage = win_job::query_process_usage(&child);
        if let Some(p) = opt.stats_path.as_deref().filter(|s| !s.is_empty()) {
            std::fs::write(p, usage.encode_execution_statistics())?;
        }
        // Terminate any orphan descendants in the job object before joining stdout/stderr
        // reader threads so inherited pipe handles are closed promptly.
        if let Some(job) = win_job.take() {
            let _ = job.terminate(0);
            drop(job);
        }
        let received_sig = take_wrapper_signal();
        let termination = if timed_out {
            Termination::Signaled(SIGALRM)
        } else if received_sig != 0 {
            Termination::Signaled(received_sig)
        } else {
            Termination::Exited(exit_status.code().unwrap_or(1))
        };
        (termination, usage)
    };
    #[cfg(all(not(unix), not(windows)))]
    let (termination, usage) = {
        let _ = (pid, &mut term_sent, kill_delay);
        let exit_status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if let Some(t) = timeout {
                if !timed_out && started.elapsed() >= t {
                    timed_out = true;
                    let _ = child.kill();
                    killed = true;
                }
            }
            if !killed && global_cancel_requested() {
                cancelled = true;
                let _ = child.kill();
                killed = true;
            }
            if let Some(c) = &opt.cancel {
                if !killed && c.is_cancelled() {
                    cancelled = true;
                    let _ = child.kill();
                    killed = true;
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        let termination = if timed_out {
            Termination::Signaled(SIGALRM)
        } else {
            Termination::Exited(exit_status.code().unwrap_or(1))
        };
        let usage = ResourceUsage::default();
        if let Some(p) = opt.stats_path.as_deref().filter(|s| !s.is_empty()) {
            std::fs::write(p, usage.encode_execution_statistics())?;
        }
        (termination, usage)
    };
    let mut outs = readers.into_iter().map(|h| h.join().unwrap_or_default());
    let stdout = if capture_out {
        outs.next().unwrap_or_default()
    } else {
        Vec::new()
    };
    let stderr = if capture_err {
        outs.next().unwrap_or_default()
    } else {
        Vec::new()
    };
    #[cfg(not(unix))]
    drop(child);

    Ok(WrapperOutcome {
        termination,
        timed_out,
        stdout,
        stderr,
        usage: Some(usage),
        wall: started.elapsed(),
        cancelled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(std::string::ToString::to_string).collect()
    }

    #[test]
    fn parses_all_options_and_command() {
        let o = parse_args(
            "pw",
            &s(&[
                "-g",
                "-t",
                "2.5",
                "--kill_delay=3",
                "-o",
                "out",
                "--stderr",
                "err",
                "-s",
                "st",
                "-d",
                "--",
                "echo",
                "-n",
                "x",
            ]),
        )
        .unwrap();
        assert!(o.graceful_sigterm && o.debug);
        assert_eq!(o.timeout_secs, 2.5);
        assert_eq!(o.kill_delay_secs, 3.0);
        assert_eq!(o.stdout_path.as_deref(), Some("out"));
        assert_eq!(o.stderr_path.as_deref(), Some("err"));
        assert_eq!(o.stats_path.as_deref(), Some("st"));
        assert_eq!(o.args, s(&["echo", "-n", "x"]));
    }

    #[test]
    fn plus_getopt_stops_at_first_non_option() {
        let o = parse_args("pw", &s(&["-t", "1", "ls", "-t", "9"])).unwrap();
        assert_eq!(o.args, s(&["ls", "-t", "9"]));
        assert_eq!(o.timeout_secs, 1.0);
    }

    #[test]
    fn usage_errors_match_c_messages() {
        let e = parse_args("pw", &s(&["-t", "abc", "--", "x"])).unwrap_err();
        assert!(e.starts_with("Invalid timeout (-t) value: abc\n\nUsage: pw -- command arg1 @args"));
        let e = parse_args("pw", &s(&["-o", "a", "-o", "b", "x"])).unwrap_err();
        assert!(e.starts_with("Cannot redirect stdout (-o) to more than one destination."));
        let e = parse_args("pw", &s(&["-e", "a", "-e", "b", "x"])).unwrap_err();
        assert!(e.starts_with("Cannot redirect stderr (-e) to more than one destination."));
        let e = parse_args("pw", &s(&["-s", "a", "-s", "b", "x"])).unwrap_err();
        assert!(e.starts_with("Cannot write stats (-s) to more than one destination."));
        let e = parse_args("pw", &s(&["-t"])).unwrap_err();
        assert!(e.starts_with("Flag -t requires an argument"));
        let e = parse_args("pw", &s(&["-z", "x"])).unwrap_err();
        assert!(e.starts_with("Unrecognized argument: -z (1)"));
        let e = parse_args("pw", &s(&["-d"])).unwrap_err();
        assert!(e.starts_with("No command specified."));
    }

    #[test]
    fn sscanf_lf_semantics() {
        assert_eq!(scan_double("10s"), Some(10.0));
        assert_eq!(scan_double(".5"), Some(0.5));
        assert_eq!(scan_double("1e2"), Some(100.0));
        assert_eq!(scan_double("-0x1.8p+2tail"), Some(-6.0));
        assert_eq!(scan_double("INF"), Some(f64::INFINITY));
        assert!(scan_double("nan").unwrap().is_nan());
        assert_eq!(scan_double("x"), None);
    }

    #[test]
    fn clustered_and_abbreviated_options() {
        let opt = parse_args("pw", &s(&["-dt5", "-gdo", "file", "--kill_d=2", "cmd"])).unwrap();
        assert!(opt.debug && opt.graceful_sigterm);
        assert_eq!(opt.timeout_secs, 5.0);
        assert_eq!(opt.kill_delay_secs, 2.0);
        assert_eq!(opt.stdout_path.as_deref(), Some("file"));
        assert_eq!(
            parse_args("pw", &s(&["--t", "3", "cmd"]))
                .unwrap()
                .timeout_secs,
            3.0
        );
        for flag in ["--debug=1", "--graceful_sigterm=1", "--s", "-dgz"] {
            assert!(parse_args("pw", &s(&[flag, "cmd"])).is_err(), "{flag}");
        }
    }

    #[test]
    fn non_finite_durations_do_not_panic() {
        assert_eq!(duration_from_secs(f64::NAN), Duration::ZERO);
        assert_eq!(duration_from_secs(f64::NEG_INFINITY), Duration::ZERO);
        assert_eq!(duration_from_secs(f64::INFINITY), Duration::MAX);
        assert_eq!(duration_from_secs(f64::MAX), Duration::MAX);
    }

    #[test]
    fn stats_proto_round_trip() {
        let u = ResourceUsage {
            utime_sec: 1,
            utime_usec: 500,
            maxrss: 4096,
            nvcsw: 7,
            ..Default::default()
        };
        let b = u.encode_execution_statistics();
        assert_eq!(ResourceUsage::decode_execution_statistics(&b).unwrap(), u);
    }

    #[cfg(unix)]
    #[test]
    fn redirects_stats_and_exit_code() {
        let d = std::env::temp_dir().join(format!("zel-pw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let o = ProcessWrapperOptions {
            stdout_path: Some(d.join("o").to_str().unwrap().into()),
            stderr_path: Some(d.join("e").to_str().unwrap().into()),
            stats_path: Some(d.join("s").to_str().unwrap().into()),
            args: s(&["/bin/sh", "-c", "echo out; echo err >&2; exit 7"]),
            ..Default::default()
        };
        let r = run(&o, None, None).unwrap();
        assert_eq!(r.termination, Termination::Exited(7));
        assert_eq!(std::fs::read_to_string(d.join("o")).unwrap(), "out\n");
        assert_eq!(std::fs::read_to_string(d.join("e")).unwrap(), "err\n");
        let st = ResourceUsage::decode_execution_statistics(&std::fs::read(d.join("s")).unwrap())
            .unwrap();
        assert!(st.maxrss > 0);
    }

    #[cfg(unix)]
    #[test]
    fn timeout_sends_term_then_kill_after_delay_and_reports_sigalrm() {
        // Child ignores SIGTERM, so only SIGKILL after the kill delay ends it.
        let o = ProcessWrapperOptions {
            timeout_secs: 0.2,
            kill_delay_secs: 0.4,
            args: s(&["/bin/sh", "-c", "trap '' TERM; sleep 30 & wait"]),
            ..Default::default()
        };
        let t = Instant::now();
        let r = run(&o, None, None).unwrap();
        assert!(r.timed_out);
        assert_eq!(r.termination, Termination::Signaled(SIGALRM));
        assert_eq!(r.termination.exit_code(), 142);
        let el = t.elapsed().as_secs_f64();
        assert!((0.55..5.0).contains(&el), "elapsed {el}");
    }

    #[cfg(unix)]
    #[test]
    fn graceful_term_lets_child_exit_within_delay() {
        let o = ProcessWrapperOptions {
            timeout_secs: 0.2,
            kill_delay_secs: 5.0,
            args: s(&[
                "/bin/sh",
                "-c",
                "trap 'echo bye; exit 0' TERM; while :; do sleep 0.05; done",
            ]),
            ..Default::default()
        };
        let t = Instant::now();
        let r = run(&o, None, None).unwrap();
        assert!(r.timed_out);
        assert!(t.elapsed().as_secs_f64() < 3.0);
        assert!(String::from_utf8_lossy(&r.stdout).contains("bye"));
    }

    #[cfg(unix)]
    #[test]
    fn orphans_are_killed_and_signal_death_is_reported() {
        let o = ProcessWrapperOptions {
            args: s(&["/bin/sh", "-c", "kill -9 $$"]),
            ..Default::default()
        };
        let r = run(&o, None, None).unwrap();
        assert_eq!(r.termination, Termination::Signaled(9));
        let o = ProcessWrapperOptions {
            args: s(&["/bin/sh", "-c", "(sleep 30 &) ; exit 0"]),
            ..Default::default()
        };
        let t = Instant::now();
        let r = run(&o, None, None).unwrap();
        assert_eq!(r.termination, Termination::Exited(0));
        assert!(t.elapsed().as_secs() < 5);
    }

    #[cfg(unix)]
    #[test]
    fn child_umask_is_022_and_runs_in_new_session() {
        let o = ProcessWrapperOptions {
            args: s(&["/bin/sh", "-c", "umask"]),
            ..Default::default()
        };
        let r = run(&o, None, None).unwrap();
        assert_eq!(String::from_utf8_lossy(&r.stdout).trim(), "0022");
    }

    /// The same command through the `posix_spawn` fast path (absolute program) and through
    /// `Command` (bare program name, which the fast path declines).
    #[cfg(unix)]
    fn both_paths(script: &str) -> [Vec<String>; 2] {
        [s(&["/bin/sh", "-c", script]), s(&["sh", "-c", script])]
    }

    #[cfg(unix)]
    fn run_both(
        script: &str,
        tweak: impl Fn(&mut ProcessWrapperOptions),
        env: Option<&std::collections::BTreeMap<String, String>>,
        cwd: Option<&str>,
    ) -> Vec<WrapperOutcome> {
        both_paths(script)
            .into_iter()
            .map(|args| {
                let mut o = ProcessWrapperOptions {
                    args,
                    ..Default::default()
                };
                tweak(&mut o);
                run(&o, env, cwd).unwrap()
            })
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn fast_path_is_taken_for_paths_and_declined_for_bare_names() {
        let spawn_it = |prog: &str| {
            let args = s(&[prog, "-c", "exit 0"]);
            let sp = spawn::spawn_session_leader(
                &args,
                None,
                None,
                true,
                spawn::Output::Pipe,
                spawn::Output::Pipe,
            )
            .unwrap();
            if let Some(sp) = &sp {
                let mut st = 0;
                // SAFETY: valid pid and out pointers.
                unsafe { wait4(sp.pid, &mut st, 0, std::ptr::null_mut()) };
            }
            sp.is_some()
        };
        assert!(spawn_it("/bin/sh"));
        assert!(!spawn_it("sh"));
    }

    #[cfg(unix)]
    #[test]
    fn spawn_paths_make_the_child_a_session_leader_with_umask_022() {
        let outs = run_both("umask; ps -o pid= -o pgid= -p $$", |_| {}, None, None);
        for r in outs {
            assert_eq!(r.termination, Termination::Exited(0));
            let text = String::from_utf8_lossy(&r.stdout).into_owned();
            let mut lines = text.lines();
            assert_eq!(lines.next().unwrap().trim(), "0022");
            let mut f = lines.next().unwrap().split_whitespace();
            let (pid, pgid) = (f.next().unwrap(), f.next().unwrap());
            assert_eq!(pid, pgid, "child must lead its own process group/session");
        }
    }

    #[cfg(unix)]
    #[test]
    fn spawn_paths_restore_default_sighup_and_clear_the_signal_mask() {
        // The daemon ignores SIGHUP and a worker thread may have signals blocked; neither may leak
        // into the action. Ignored signals survive `exec`, so this fails unless they are reset.
        // SAFETY: plain signal/mask calls on this thread; restored below.
        let (old, mask_old) = unsafe {
            let old = signal(1, 1);
            let mut block = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut block);
            libc::sigaddset(&mut block, libc::SIGUSR1);
            let mut mask_old = std::mem::zeroed::<libc::sigset_t>();
            libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut mask_old);
            (old, mask_old)
        };
        let hup = run_both("kill -HUP $$; echo survived", |_| {}, None, None);
        let usr1 = run_both("kill -USR1 $$; echo survived", |_| {}, None, None);
        // SAFETY: restores what was saved above.
        unsafe {
            signal(1, old);
            libc::pthread_sigmask(libc::SIG_SETMASK, &mask_old, std::ptr::null_mut());
        }
        for r in hup {
            assert_eq!(r.termination, Termination::Signaled(1));
        }
        for r in usr1 {
            assert_eq!(r.termination, Termination::Signaled(libc::SIGUSR1));
        }
    }

    #[cfg(unix)]
    #[test]
    fn spawn_paths_close_cloexec_fds_and_honor_stdin_cwd_and_env() {
        use std::os::fd::AsRawFd;
        let leaked = std::fs::File::open("/dev/null").unwrap(); // O_CLOEXEC
        let fd = leaked.as_raw_fd();
        let dir = std::env::temp_dir().join(format!("zel-pw-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut env = std::collections::BTreeMap::new();
        env.insert("FOO".to_string(), "bar baz".to_string());
        env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
        let script = format!(
            "if (: <&{fd}) 2>/dev/null; then echo leaked; else echo closed; fi; \
             pwd -P; echo \"$FOO:${{HOME-unset}}\"; cat | wc -c"
        );
        let outs = run_both(
            &script,
            |o| o.close_stdin = true,
            Some(&env),
            Some(dir.to_str().unwrap()),
        );
        let want = format!(
            "closed\n{}\nbar baz:unset\n",
            dir.canonicalize().unwrap().display()
        );
        for r in outs {
            assert_eq!(r.termination, Termination::Exited(0));
            let out = String::from_utf8_lossy(&r.stdout).into_owned();
            assert!(out.starts_with(&want), "{out:?}");
            assert_eq!(out[want.len()..].trim(), "0", "stdin must be /dev/null");
        }
        drop(leaked);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn relative_program_paths_resolve_against_the_child_cwd() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("zel-pw-rel-{}", std::process::id()));
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let tool = d.join("bin/tool");
        std::fs::write(&tool, "#!/bin/sh\necho rel-ok\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The program path is relative to `cwd`, not to the daemon's directory (macOS
        // `posix_spawn` misreports a relative path combined with a chdir as `ENOENT`).
        for prog in ["./bin/tool", "bin/tool", "bin/../bin/tool"] {
            let o = ProcessWrapperOptions {
                args: s(&[prog]),
                ..Default::default()
            };
            let r = run(&o, None, Some(d.to_str().unwrap())).unwrap();
            assert_eq!(r.termination, Termination::Exited(0), "{prog}");
            assert_eq!(r.stdout, b"rel-ok\n", "{prog}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn spawn_paths_redirect_one_stream_and_pipe_the_other() {
        let d = std::env::temp_dir().join(format!("zel-pw-mix-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        for (i, args) in both_paths("echo out; echo err >&2").into_iter().enumerate() {
            let f = d.join(format!("o{i}"));
            let o = ProcessWrapperOptions {
                stdout_path: Some(f.to_str().unwrap().into()),
                args,
                ..Default::default()
            };
            let r = run(&o, None, None).unwrap();
            assert_eq!(std::fs::read_to_string(&f).unwrap(), "out\n");
            assert!(r.stdout.is_empty());
            assert_eq!(r.stderr, b"err\n");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn spawn_paths_report_start_failures_and_kill_the_whole_group_on_timeout() {
        for prog in ["/nonexistent/zel-no-such-tool", "zel-no-such-tool"] {
            let o = ProcessWrapperOptions {
                args: s(&[prog]),
                ..Default::default()
            };
            let e = run(&o, None, None).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{prog}");
            assert!(is_start_failure(&e), "{prog}");
        }
        let d = std::env::temp_dir().join(format!("zel-pw-grp-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        for (i, args) in both_paths(&format!("sleep 30 & echo $! > {}/pid; wait", d.display()))
            .into_iter()
            .enumerate()
        {
            let _ = std::fs::remove_file(d.join("pid"));
            let o = ProcessWrapperOptions {
                timeout_secs: 0.3,
                kill_delay_secs: 0.1,
                args,
                ..Default::default()
            };
            let r = run(&o, None, None).unwrap();
            assert!(r.timed_out, "variant {i}");
            assert_eq!(r.termination, Termination::Signaled(SIGALRM));
            let pid: i32 = std::fs::read_to_string(d.join("pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            // The grandchild shares the child's process group, so the group kill reached it.
            let mut gone = false;
            for _ in 0..100 {
                // SAFETY: signal 0 only checks for existence.
                if unsafe { kill(pid, 0) } != 0 {
                    gone = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(gone, "grandchild {pid} survived the timeout");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn waiting_returns_promptly_on_exit_and_on_cancel() {
        let o = ProcessWrapperOptions {
            args: s(&["/bin/sh", "-c", "exit 3"]),
            ..Default::default()
        };
        let t = Instant::now();
        for _ in 0..50 {
            assert_eq!(
                run(&o, None, None).unwrap().termination,
                Termination::Exited(3)
            );
        }
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());

        let flag = CancelFlag::new();
        let f2 = flag.clone();
        let o = ProcessWrapperOptions {
            args: s(&["/bin/sh", "-c", "sleep 30"]),
            cancel: Some(flag),
            ..Default::default()
        };
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            f2.cancel();
        });
        let t = Instant::now();
        let r = run(&o, None, None).unwrap();
        h.join().unwrap();
        assert!(r.cancelled);
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn spawn_works_when_the_parent_has_stdio_descriptors_closed() {
        // Re-run this test in its own process that then closes fds 0-2, so pipes and redirect
        // files land on descriptors 0-2 and the file actions must not clobber them.
        if std::env::var_os("ZEL_PW_CLOSED_STDIO_CHILD").is_none() {
            let exe = std::env::current_exe().unwrap();
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg("exec \"$0\" --exact process_wrapper::tests::spawn_works_when_the_parent_has_stdio_descriptors_closed --test-threads=1 >/dev/null 2>&1")
                .arg(exe)
                .env("ZEL_PW_CLOSED_STDIO_CHILD", "1")
                .status()
                .unwrap();
            assert!(out.success(), "child test failed: {out:?}");
            return;
        }
        // Rust re-opens closed standard streams at start-up, so close them now (single test thread).
        struct Restore([i32; 3]);
        impl Drop for Restore {
            fn drop(&mut self) {
                // SAFETY: puts the saved standard streams back (libtest prints after the test).
                unsafe {
                    for (i, saved) in self.0.iter().enumerate() {
                        libc::dup2(*saved, i as i32);
                        libc::close(*saved);
                    }
                }
            }
        }
        // SAFETY: single test thread; the saved copies keep the original streams alive.
        let _restore = unsafe {
            let saved = [0, 1, 2].map(|fd| libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10));
            libc::close(0);
            libc::close(1);
            libc::close(2);
            Restore(saved)
        };
        let d = std::env::temp_dir().join(format!("zel-pw-closed-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("o");
        for stdout_path in [None, Some(f.to_str().unwrap().to_string())] {
            let o = ProcessWrapperOptions {
                stdout_path,
                args: s(&["/bin/sh", "-c", "echo out; echo err >&2"]),
                close_stdin: true,
                ..Default::default()
            };
            let r = run(&o, None, None).unwrap();
            assert_eq!(r.termination, Termination::Exited(0));
            assert_eq!(r.stderr, b"err\n");
            if o.stdout_path.is_none() {
                assert_eq!(r.stdout, b"out\n");
            } else {
                assert_eq!(std::fs::read_to_string(&f).unwrap(), "out\n");
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn empty_and_dash_redirects_dev_null_and_child_sigpipe_default() {
        // `-o "" -o real` accepts the second `-o` because empty string means unset.
        let parsed = parse_args("pw", &s(&["-o", "", "-o", "/dev/null", "--", "true"])).unwrap();
        assert_eq!(parsed.stdout_path.as_deref(), Some("/dev/null"));

        // Redirecting to `/dev/null` works without `ftruncate` EINVAL, and `-` means no file redirect.
        let o = ProcessWrapperOptions {
            stdout_path: Some("-".into()),
            stderr_path: Some("/dev/null".into()),
            args: s(&["/bin/sh", "-c", "echo live_out; echo discarded_err >&2"]),
            ..Default::default()
        };
        let r = run(&o, None, None).unwrap();
        assert_eq!(r.termination, Termination::Exited(0));
        assert_eq!(r.stdout, b"live_out\n");
        assert!(r.stderr.is_empty());

        // Child receives SIGPIPE with default disposition instead of inheriting Rust's SIG_IGN.
        let o = ProcessWrapperOptions {
            args: s(&["/bin/sh", "-c", "kill -PIPE $$"]),
            ..Default::default()
        };
        let r = run(&o, None, None).unwrap();
        assert_eq!(r.termination, Termination::Signaled(SIGPIPE));
    }

    #[test]
    fn command_line_builder() {
        let b = CommandLineBuilder {
            wrapper: "/pw".into(),
            args: s(&["a", "b"]),
            timeout: Some(Duration::from_secs(5)),
            kill_delay: Some(Duration::from_secs(15)),
            stats_path: Some("/s".into()),
            ..Default::default()
        };
        assert_eq!(
            b.build(),
            s(&[
                "/pw",
                "--timeout=5",
                "--kill_delay=15",
                "--stats=/s",
                "a",
                "b"
            ])
        );
    }

    #[test]
    fn windows_argv0_normalization_replaces_forward_slashes() {
        assert_eq!(
            normalize_windows_argv0("C:/Windows/system32/cmd.exe"),
            r"C:\Windows\system32\cmd.exe"
        );
        assert_eq!(
            normalize_windows_argv0("bazel-out/x64_windows-fastbuild/bin/tool.exe"),
            r"bazel-out\x64_windows-fastbuild\bin\tool.exe"
        );
        assert_eq!(normalize_windows_argv0("cmd.exe"), "cmd.exe");
    }

    #[cfg(windows)]
    #[test]
    fn windows_cmd_exe_accepts_forward_slashed_comspec_and_raw_args() {
        let dir = std::env::temp_dir().join(format!("zel-pw-cmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub dir")).unwrap();
        std::fs::write(dir.join("a.txt"), "hello ").unwrap();
        std::fs::write(dir.join("b_nospace.txt"), "world\n").unwrap();
        std::fs::write(dir.join("sub dir").join("b.txt"), "world\n").unwrap();

        let comspec = std::env::var("ComSpec")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".to_string())
            .replace('\\', "/");
        let o1 = ProcessWrapperOptions {
            args: vec![
                comspec,
                "/d".into(),
                "/s".into(),
                "/c".into(),
                r"copy /y /b a.txt+b_nospace.txt out1.txt >nul".into(),
            ],
            ..Default::default()
        };
        let r1 = run(&o1, None, Some(dir.to_str().unwrap())).unwrap();
        assert_eq!(
            r1.termination,
            Termination::Exited(0),
            "stderr={}",
            String::from_utf8_lossy(&r1.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("out1.txt")).unwrap(),
            "hello world\n"
        );

        let o2 = ProcessWrapperOptions {
            args: vec![
                "cmd.exe".into(),
                "/S".into(),
                "/E:ON".into(),
                "/V:ON".into(),
                "/D".into(),
                "/c".into(),
                r#"copy /y /b "a.txt"+"sub dir\b.txt" "out2.txt" >nul"#.into(),
            ],
            ..Default::default()
        };
        let r2 = run(&o2, None, Some(dir.to_str().unwrap())).unwrap();
        assert_eq!(
            r2.termination,
            Termination::Exited(0),
            "stderr={}",
            String::from_utf8_lossy(&r2.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("out2.txt")).unwrap(),
            "hello world\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn graceful_sigterm_forwards_term_and_reports_sigterm() {
        let cancel = CancelFlag::new();
        let cancel_bg = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            cancel_bg.cancel();
        });
        let o = ProcessWrapperOptions {
            graceful_sigterm: true,
            kill_delay_secs: 5.0,
            cancel: Some(cancel),
            args: s(&[
                "/bin/sh",
                "-c",
                "trap 'echo got_term; exit 0' TERM; while :; do sleep 0.05; done",
            ]),
            ..Default::default()
        };
        let t = Instant::now();
        let r = run(&o, None, None).unwrap();
        assert!(r.cancelled);
        assert_eq!(r.termination, Termination::Signaled(SIGTERM));
        assert_eq!(r.termination.exit_code(), 143);
        assert!(t.elapsed().as_secs_f64() < 3.0);
        assert!(String::from_utf8_lossy(&r.stdout).contains("got_term"));
    }

    #[test]
    fn windows_job_struct_layouts_and_process_time_conversion() {
        assert_eq!(std::mem::size_of::<FileTime>(), 8);
        assert_eq!(std::mem::size_of::<IoCounters>(), 48);
        if std::mem::size_of::<usize>() == 8 {
            assert_eq!(std::mem::size_of::<JobObjectBasicLimitInformation>(), 64);
            assert_eq!(
                std::mem::size_of::<JobObjectExtendedLimitInformation>(),
                144
            );
        } else {
            assert_eq!(std::mem::size_of::<JobObjectBasicLimitInformation>(), 48);
            assert_eq!(
                std::mem::size_of::<JobObjectExtendedLimitInformation>(),
                112
            );
        }

        assert_eq!(
            filetime_to_u64(0xDEAD_BEEF, 0x0000_0001),
            0x0000_0001_DEAD_BEEF
        );
        // 1.25s user (12_500_000 ticks), 0.500_003s kernel (5_000_030 ticks).
        let u = resource_usage_from_windows_times(5_000_030, 12_500_000);
        assert_eq!(u.utime_sec, 1);
        assert_eq!(u.utime_usec, 250_000);
        assert_eq!(u.stime_sec, 0);
        assert_eq!(u.stime_usec, 500_003);
        assert_eq!(u.user_time(), Duration::from_micros(1_250_000));
        assert_eq!(u.system_time(), Duration::from_micros(500_003));
    }

    #[cfg(windows)]
    #[test]
    fn windows_job_object_terminates_timeout_and_collects_stats() {
        let dir = std::env::temp_dir().join(format!("zel-pw-job-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stats_path = dir.join("stats.pb");

        // Timeout should terminate the job object and report SIGALRM promptly.
        let o = ProcessWrapperOptions {
            timeout_secs: 0.3,
            stats_path: Some(stats_path.to_string_lossy().into_owned()),
            args: vec![
                "cmd.exe".into(),
                "/d".into(),
                "/c".into(),
                "ping -n 30 127.0.0.1 >nul".into(),
            ],
            ..Default::default()
        };
        let t = Instant::now();
        let r = run(&o, None, None).unwrap();
        assert!(r.timed_out);
        assert_eq!(r.termination, Termination::Signaled(SIGALRM));
        assert!(
            t.elapsed().as_secs_f64() < 10.0,
            "job object timeout took {:?}",
            t.elapsed()
        );
        let decoded =
            ResourceUsage::decode_execution_statistics(&std::fs::read(&stats_path).unwrap())
                .unwrap();
        assert_eq!(Some(decoded), r.usage);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
