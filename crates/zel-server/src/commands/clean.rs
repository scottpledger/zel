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

//! `clean` (`CleanCommand`): output cleaning, `--expunge`, `--async`, `--expunge_async`, removal
//! of the convenience symlinks and server shutdown on expunge.

use super::product_name;
use crate::{writeln_bytes, BlazeRuntime};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use zel_options::ParsedCommandOptions;
use zel_util::ExitCode;

fn random_uuid_string() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    } else {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        b[..8].copy_from_slice(&(t as u64).to_le_bytes());
        b[8..].copy_from_slice(&((t >> 64) as u64).to_le_bytes());
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// `AsyncDirectoryCleaner.moveToTempDirectory`: `<parent>/<name>_tmp_<pid>_<uuid>`.
fn move_to_temp(path: &Path) -> std::io::Result<PathBuf> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "Cannot move root directory {} to temporary directory",
                path.display()
            ),
        )
    })?;
    let uuid = random_uuid_string();
    let base = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = parent.join(format!("{base}_tmp_{}_{uuid}", std::process::id()));
    std::fs::rename(path, &temp)?;
    Ok(temp)
}

/// `AsyncDirectoryCleaner.spawnDaemonizedDeletion` without the `daemonize` helper: a detached
/// shell (own process group) that makes directories writable and removes the tree.
#[cfg(unix)]
fn spawn_deletion(parent: &Path, name: &str) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "/usr/bin/find \"./$1\" -type d -not -perm -u=rwx -exec /bin/chmod -f u=rwx {} +; /bin/rm -rf \"./$1\"",
            "_",
            name,
        ])
        .current_dir(parent)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
}

#[cfg(windows)]
fn spawn_deletion(parent: &Path, name: &str) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--internal_async_clean")
        .arg(parent.join(name))
        .current_dir(parent.parent().unwrap_or(parent))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    crate::sys::spawn_without_inherited_stdio(&mut command).map(|_| ())
}

#[cfg(windows)]
pub fn run_async_deletion(target: &Path) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        make_writable_tree(target);
        match std::fs::remove_dir_all(target) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(windows)]
pub fn expunge_marker_path(output_base: &Path) -> PathBuf {
    let name = output_base
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    output_base.with_file_name(format!("{name}.zel-expunging"))
}

#[cfg(windows)]
fn spawn_expunge_deletion(
    output_base: &Path,
    marker: &Path,
    server_pid: u32,
) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--internal_async_clean")
        .arg(output_base)
        .arg("--expunge_after_server_exit")
        .arg(server_pid.to_string())
        .arg(marker)
        .current_dir(output_base.parent().unwrap_or(output_base))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    crate::sys::spawn_without_inherited_stdio(&mut command).map(|_| ())
}

#[cfg(windows)]
struct WindowsOutputBaseLock(std::fs::File);

#[cfg(windows)]
impl Drop for WindowsOutputBaseLock {
    fn drop(&mut self) {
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
            fn UnlockFileEx(
                h_file: *mut core::ffi::c_void,
                dw_reserved: u32,
                n_low: u32,
                n_high: u32,
                lp_overlapped: *mut Overlapped,
            ) -> i32;
        }
        let mut overlapped = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 4096,
            offset_high: 0,
            event: std::ptr::null_mut(),
        };
        unsafe {
            let _ = UnlockFileEx(
                self.0.as_raw_handle(),
                0,
                1,
                0,
                &mut overlapped,
            );
        }
    }
}

#[cfg(windows)]
fn lock_output_base(target: &Path) -> std::io::Result<WindowsOutputBaseLock> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use std::time::{Duration, Instant};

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
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0x0000_0001 | 0x0000_0002 | 0x0000_0004)
            .open(target.join("lock"))?;
        let mut overlapped = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 4096,
            offset_high: 0,
            event: std::ptr::null_mut(),
        };
        let locked = unsafe {
            LockFileEx(
                file.as_raw_handle(),
                LOCKFILE_FAIL_IMMEDIATELY | LOCKFILE_EXCLUSIVE_LOCK,
                0,
                1,
                0,
                &mut overlapped,
            )
        };
        if locked != 0 {
            return Ok(WindowsOutputBaseLock(file));
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(33) {
            return Err(err);
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for the output-base lock",
            ));
        }
        drop(file);
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(windows)]
pub fn run_async_expunge_deletion(
    target: &Path,
    server_pid: u32,
    marker: &Path,
) -> std::io::Result<()> {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(60);
    while crate::sys::process_alive(server_pid as i32) {
        if Instant::now() >= deadline {
            let _ = std::fs::remove_file(marker);
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for the server to exit",
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let result = (|| {
        let _lock = lock_output_base(target)?;
        if !marker.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "output-base expunge marker disappeared",
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        let moved = loop {
            match move_to_temp(target) {
                Ok(path) => break path,
                Err(e) if Instant::now() < deadline => {
                    if e.kind() == std::io::ErrorKind::NotFound && !target.exists() {
                        return Ok(None);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => return Err(e),
            }
        };
        drop(_lock);
        run_async_deletion(&moved)?;
        Ok(Some(()))
    })();
    match result {
        Ok(_) => match std::fs::remove_file(marker) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        },
        Err(e) => {
            let _ = std::fs::remove_file(marker);
            Err(e)
        }
    }
}

#[cfg(all(not(unix), not(windows)))]
fn spawn_deletion(parent: &Path, name: &str) -> std::io::Result<()> {
    let target = parent.join(name);
    std::thread::spawn(move || {
        make_writable_tree(&target);
        if let Err(e) = std::fs::remove_dir_all(&target) {
            eprintln!("Failed to delete {}: {e}", target.display());
        }
    });
    Ok(())
}

/// `deleteTreesBelow`: removes everything inside `dir` but keeps `dir`.
fn delete_trees_below(dir: &Path) -> std::io::Result<()> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in rd.flatten() {
        let p = entry.path();
        make_writable_tree(&p);
        let md = std::fs::symlink_metadata(&p)?;
        if md.is_dir() {
            std::fs::remove_dir_all(&p)?;
        } else {
            std::fs::remove_file(&p)?;
        }
    }
    Ok(())
}

/// Output trees may be read-only (`chmod -w` on artifacts); make directories writable first.
fn make_writable_tree(p: &Path) {
    if let Ok(md) = std::fs::symlink_metadata(p) {
        if zel_vfs::is_junction_or_symlink(p) {
            return;
        }
        #[cfg(unix)]
        if md.is_dir() {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755));
            if let Ok(rd) = std::fs::read_dir(p) {
                for e in rd.flatten() {
                    make_writable_tree(&e.path());
                }
            }
        }
        #[cfg(not(unix))]
        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut perms = md.permissions();
            if perms.readonly() {
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(p, perms);
            }
            if md.is_dir() {
                if let Ok(rd) = std::fs::read_dir(p) {
                    for e in rd.flatten() {
                        make_writable_tree(&e.path());
                    }
                }
            }
        }
    }
}

impl BlazeRuntime {
    /// `OutputDirectoryLinksUtils.removeOutputDirectoryLinks`.
    fn remove_convenience_symlinks(&self, prefix: &str, stderr: &mut Vec<u8>) {
        if prefix.starts_with('/')
            || Path::new(prefix)
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return;
        }
        let ws = self.dirs.workspace_dir.path_string();
        if ws.is_empty() {
            return;
        }
        let ws_name = Path::new(ws)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut failures = Vec::new();
        for suffix in [ws_name.as_str(), "out", "bin", "testlogs", "genfiles"] {
            let name = format!("{prefix}{suffix}");
            let link = Path::new(ws).join(&name);
            if zel_vfs::is_junction_or_symlink(&link) {
                if let Err(e) = zel_vfs::remove_junction_or_symlink(&link) {
                    failures.push(format!("{}: {e}", link.display()));
                }
            }
        }
        // `removeDirectoryAndParents(workspace, prefix)`: a prefix naming a directory, e.g. `out/`.
        if prefix.contains('/') {
            let base = if prefix.ends_with('/') {
                Some(PathBuf::from(prefix.trim_end_matches('/')))
            } else {
                Path::new(prefix).parent().map(Path::to_path_buf)
            };
            let mut dir = base;
            while let Some(d) = dir {
                if d.as_os_str().is_empty() || d == Path::new(".") {
                    break;
                }
                if std::fs::remove_dir(Path::new(ws).join(&d)).is_err() {
                    break;
                }
                dir = d.parent().map(Path::to_path_buf);
            }
        }
        if !failures.is_empty() {
            writeln_bytes(
                stderr,
                &format!(
                    "WARNING: failed to remove one or more convenience symlinks for prefix '{prefix}':\n  {}",
                    failures.join("\n  ")
                ),
            );
        }
    }

    /// `CleanCommand.exec`.
    pub(crate) fn cmd_clean(
        &self,
        args: &[String],
        _stdout: &mut [u8],
        stderr: &mut Vec<u8>,
        termination_expected: &mut bool,
    ) -> ExitCode {
        let parsed = match ParsedCommandOptions::parse_for_command("clean", args) {
            Ok(p) => p,
            Err(e) => {
                writeln_bytes(stderr, &e.format_bazel_error());
                return ExitCode::COMMAND_LINE_ERROR;
            }
        };
        if !parsed.targets.is_empty() {
            writeln_bytes(
                stderr,
                &format!(
                    "ERROR: Unrecognized arguments: {}",
                    parsed.targets.join(" ")
                ),
            );
            return ExitCode::COMMAND_LINE_ERROR;
        }
        let expunge =
            parsed.expunge || parsed.expunge_async || parsed.get_bool("expunge").unwrap_or(false);
        let r#async = parsed.get_bool("async").unwrap_or(false) || parsed.expunge_async;
        let async_ok = cfg!(any(unix, windows));
        let r#async = if r#async && !async_ok {
            let fallback = if expunge {
                "--expunge"
            } else {
                "synchronous clean"
            };
            writeln_bytes(
                stderr,
                &format!("INFO: --async cannot be used on non-Linux platforms, falling back to {fallback}"),
            );
            false
        } else {
            r#async
        };
        let banner = if r#async || !async_ok {
            "Starting clean."
        } else {
            "Starting clean (this may take a while). Use --async if the clean takes more than several minutes."
        };
        writeln_bytes(stderr, &format!("INFO: {banner}"));

        let output_base = PathBuf::from(self.dirs.output_base.path_string());
        let fail = |stderr: &mut Vec<u8>, msg: String| {
            writeln_bytes(stderr, &format!("ERROR: {msg}"));
            ExitCode::LOCAL_ENVIRONMENTAL_ERROR
        };

        // `clearCaches` + `WorkerModule.beforeCommand`: shut down persistent workers and clear caches.
        crate::exec_phase::shutdown_worker_pools(self.dirs.output_base.path_string());
        for cache_name in ["action_cache", "action_cache.bad", "action_cache.tmp"] {
            let p = output_base.join(cache_name);
            if let Ok(md) = std::fs::symlink_metadata(&p) {
                let res = if md.is_dir() {
                    make_writable_tree(&p);
                    std::fs::remove_dir_all(&p)
                } else {
                    std::fs::remove_file(&p)
                };
                if let Err(e) = res {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        return fail(stderr, format!("{}: {e}", p.display()));
                    }
                }
            }
        }
        let _ = self.fs.delete(&self.dirs.action_cache_file());
        if let Ok(cache) = self.action_cache.lock() {
            cache.clear();
        }
        self.repo_resolver.invalidate_cache();
        self.invalidate_analysis_cache();
        *self.eval_memo.lock().unwrap_or_else(|e| e.into_inner()) =
            (String::new(), Default::default(), false);

        let symlink_prefix = match parsed.get_str("symlink_prefix") {
            Some(p) => p.to_string(),
            None => format!("{}-", product_name()),
        };

        self.configure_watchfs(&parsed);
        if expunge && !r#async {
            self.skyframe.evaluator.clear();
            self.skyframe.reset_diff_awareness();
            // Delete the subdirectories first, keeping server directory intact until daemon shutdown
            make_writable_tree(&output_base);
            if let Ok(rd) = std::fs::read_dir(&output_base) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if p.file_name().map(|n| n == "server").unwrap_or(false) {
                        continue;
                    }
                    make_writable_tree(&p);
                    if p.is_dir() {
                        let _ = std::fs::remove_dir_all(&p);
                    } else {
                        let _ = std::fs::remove_file(&p);
                    }
                }
            }
        } else if expunge {
            self.skyframe.evaluator.clear();
            self.skyframe.reset_diff_awareness();
            #[cfg(windows)]
            {
                let marker = expunge_marker_path(&output_base);
                if let Err(e) = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&marker)
                {
                    return fail(stderr, format!("{}: {e}", marker.display()));
                }
                if let Err(e) = spawn_expunge_deletion(&output_base, &marker, self.server_pid) {
                    let _ = std::fs::remove_file(&marker);
                    return fail(stderr, format!("{}: {e}", output_base.display()));
                }
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Output base scheduled to be moved to {} for deletion",
                        output_base.display()
                    ),
                );
            }
            #[cfg(not(windows))]
            match move_to_temp(&output_base) {
                Ok(tmp) => {
                    let real_tmp = std::fs::canonicalize(&tmp).unwrap_or_else(|_| tmp.clone());
                    writeln_bytes(
                        stderr,
                        &format!(
                            "INFO: Output base moved to {} for deletion",
                            real_tmp.display()
                        ),
                    );
                    let name = tmp
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if let Err(e) = spawn_deletion(tmp.parent().unwrap_or(Path::new("/")), &name) {
                        return fail(stderr, format!("{}: {e}", real_tmp.display()));
                    }
                }
                Err(e) => return fail(stderr, format!("{}: {e}", output_base.display())),
            }
        } else {
            self.skyframe.evaluator.clear();
            self.skyframe.reset_diff_awareness();
            let execroot = output_base.join("execroot");
            let is_symlink = std::fs::symlink_metadata(&execroot)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if is_symlink {
                if let Err(e) = std::fs::remove_file(&execroot) {
                    return fail(stderr, format!("{}: {e}", execroot.display()));
                }
            } else if r#async {
                if execroot.exists() {
                    match move_to_temp(&execroot) {
                        Ok(tmp) => {
                            let real_tmp =
                                std::fs::canonicalize(&tmp).unwrap_or_else(|_| tmp.clone());
                            writeln_bytes(
                                stderr,
                                &format!(
                                    "INFO: Output tree moved to {} for deletion",
                                    real_tmp.display()
                                ),
                            );
                            let name = tmp
                                .file_name()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            if let Err(e) =
                                spawn_deletion(tmp.parent().unwrap_or(Path::new("/")), &name)
                            {
                                return fail(stderr, format!("{}: {e}", tmp.display()));
                            }
                        }
                        Err(e) => return fail(stderr, format!("{}: {e}", execroot.display())),
                    }
                }
            } else {
                make_writable_tree(&execroot);
                if let Err(e) = delete_trees_below(&execroot) {
                    return fail(stderr, format!("{}: {e}", execroot.display()));
                }
            }
        }

        self.remove_convenience_symlinks(&symlink_prefix, stderr);

        if expunge {
            // `BlazeCommandResult.shutdownOnSuccess()`.
            self.shutdown_requested.store(true, Ordering::SeqCst);
            self.skip_action_cache_save.store(true, Ordering::SeqCst);
            if !r#async {
                self.expunge_requested.store(true, Ordering::SeqCst);
            }
            *termination_expected = true;
        }
        ExitCode::SUCCESS
    }
}
