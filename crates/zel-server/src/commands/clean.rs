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
use crate::{writeln_bytes, ServerRuntime};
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

/// `--expunge_async` on the output base.
#[cfg(not(windows))]
fn move_output_base_to_temp(output_base: &Path) -> std::io::Result<PathBuf> {
    move_to_temp(output_base)
}

/// Windows refuses to rename a directory while any file below it is open, and during the
/// command the server (`server/jvm.out`) holds handles inside the output base. Move every entry
/// that can be moved into a fresh sibling temp directory now and leave `lock` (the client's
/// output-base lock; renaming it would let another command lock a new file) and whatever is still
/// open for a detached helper. Each directory left behind is stamped with a one-off marker file;
/// the helper waits for this process (the old server) to exit, takes the output-base lock, and
/// deletes only the directories that carry the marker, so it can never remove files that a later
/// command created at the same paths.
#[cfg(windows)]
fn move_output_base_to_temp(output_base: &Path) -> std::io::Result<PathBuf> {
    match move_to_temp(output_base) {
        Ok(tmp) => return Ok(tmp),
        Err(e) if e.kind() != std::io::ErrorKind::PermissionDenied => return Err(e),
        Err(_) => {}
    }
    let parent = output_base.parent().unwrap_or(Path::new("/"));
    let base = output_base
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = parent.join(format!(
        "{base}_tmp_{}_{}",
        std::process::id(),
        random_uuid_string()
    ));
    std::fs::create_dir(&temp)?;
    let mut moved = Vec::new();
    let mut left_behind = Vec::new();
    let entries = match std::fs::read_dir(output_base) {
        Ok(rd) => rd.flatten().collect::<Vec<_>>(),
        Err(e) => {
            let _ = std::fs::remove_dir(&temp);
            return Err(e);
        }
    };
    for entry in entries {
        if entry.file_name() == "lock" {
            continue;
        }
        let to = temp.join(entry.file_name());
        if std::fs::rename(entry.path(), &to).is_ok() {
            moved.push((entry.path(), to));
        } else {
            left_behind.push(entry.path());
        }
    }
    let token = random_uuid_string();
    let marker = leftover_marker_name(&token);
    // Only the server's own directory (it holds the open `jvm.out`) may stay behind, and only as a
    // real directory: anything else (another entry, a file, a junction) cannot be tracked safely.
    let mut result = Ok(());
    for path in &left_behind {
        let is_server_dir = path.file_name().is_some_and(|n| n == "server")
            && std::fs::symlink_metadata(path)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        result = if is_server_dir {
            std::fs::write(path.join(&marker), b"")
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("cannot move {} out of the output base", path.display()),
            ))
        };
        if result.is_err() {
            break;
        }
    }
    if result.is_ok() {
        result = spawn_helper(
            "--internal_async_expunge_leftover",
            &[
                output_base.as_os_str(),
                std::ffi::OsStr::new(&std::process::id().to_string()),
                std::ffi::OsStr::new(&token),
            ],
            &parent.join("async-clean.log"),
        );
    }
    if let Err(e) = result {
        // Put everything back so a failed command leaves the output base as it found it.
        for path in &left_behind {
            let _ = std::fs::remove_file(path.join(&marker));
        }
        for (from, to) in moved.into_iter().rev() {
            let _ = std::fs::rename(to, from);
        }
        let _ = std::fs::remove_dir(&temp);
        return Err(e);
    }
    Ok(temp)
}

/// Prefix of the marker file stamped into the `server` directory that `--expunge_async` left
/// behind. `start_server` removes stale markers, so a marker means the directory was not reused.
pub const LEFTOVER_MARKER_PREFIX: &str = ".zel_expunge_leftover_";

/// Name of the marker file for one expunge.
#[cfg(windows)]
pub fn leftover_marker_name(token: &str) -> String {
    format!("{LEFTOVER_MARKER_PREFIX}{token}")
}

/// `AsyncDirectoryCleaner.spawnDaemonizedDeletion` without the `daemonize` helper: this binary
/// re-executes itself detached (own process group on Unix) with `--internal_async_clean`, so no
/// host `sh`/`find`/`chmod`/`rm` is needed.
fn spawn_deletion(parent: &Path, name: &str) -> std::io::Result<()> {
    // The helper runs from `parent`, so hand it a path that does not depend on its cwd.
    let target = std::path::absolute(parent.join(name)).unwrap_or_else(|_| parent.join(name));
    if spawn_helper(
        "--internal_async_clean",
        &[target.as_os_str()],
        &parent.join("async-clean.log"),
    )
    .is_ok()
    {
        return Ok(());
    }
    // The executable may be gone (unlinked or replaced while running). A thread would die with
    // this process, so delete synchronously instead.
    run_async_deletion(&target)
}

#[cfg(unix)]
fn spawn_helper(flag: &str, args: &[&std::ffi::OsStr], _log: &Path) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let cwd = Path::new(args[0]).parent().unwrap_or(Path::new("/"));
    Command::new(std::env::current_exe()?)
        .arg(flag)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
}

/// Runs this binary detached with `<flag> <args...>` (see `zel-client`'s `main`).
#[cfg(windows)]
fn spawn_helper(flag: &str, args: &[&std::ffi::OsStr], log: &Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?;
    // Never start inside the directories being deleted: a working directory is an open handle.
    let cwd = Path::new(args[0])
        .parent()
        .and_then(Path::parent)
        .or_else(|| Path::new(args[0]).parent())
        .unwrap_or(Path::new(args[0]));
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg(flag)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    // The server's own stdout/stderr are `server/jvm.out`; the helper must not inherit them or it
    // would keep the log open and block the deletion it exists to perform.
    crate::sys::spawn_without_inherited_stdio(&mut cmd).map(|_| ())
}

pub fn run_async_deletion(target: &Path) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        make_writable_tree(target);
        let is_dir = std::fs::symlink_metadata(target)
            .map(|m| m.is_dir())
            .unwrap_or(true);
        let res = if is_dir {
            std::fs::remove_dir_all(target)
        } else {
            std::fs::remove_file(target)
        };
        match res {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) if cfg!(windows) && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(e),
        }
    }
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

/// Entries of `<output_base>/server` that stay until the daemon exits: the pid file (the client
/// uses it to recognise the server while it waits for it to exit) and, on Windows, `jvm.out`
/// (held open by the daemon's own stdio and not deletable while it runs).
fn server_dir_entry_outlives_command(name: &std::ffi::OsStr) -> bool {
    name == "server.pid.txt" || (cfg!(windows) && name == "jvm.out")
}

/// Deletes everything below the server directory that does not need to outlive the command and
/// returns one message per entry that could not be deleted.
fn delete_server_dir_contents(server_dir: &Path) -> Vec<String> {
    let mut failures = Vec::new();
    // A symlink / junction is never traversed (its target is not ours to delete). It is left in
    // place like the pid file below it, and removed (as a link) when the daemon exits.
    if zel_vfs::is_junction_or_symlink(server_dir) {
        return failures;
    }
    let rd = match std::fs::read_dir(server_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return failures,
        Err(e) => {
            failures.push(format!("{}: {e}", server_dir.display()));
            return failures;
        }
    };
    for entry in rd {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                failures.push(format!("{}: {e}", server_dir.display()));
                continue;
            }
        };
        if server_dir_entry_outlives_command(&entry.file_name()) {
            continue;
        }
        let p = entry.path();
        make_writable_tree(&p);
        let is_dir = std::fs::symlink_metadata(&p)
            .map(|m| m.is_dir())
            .unwrap_or(false);
        let res = if zel_vfs::is_junction_or_symlink(&p) {
            std::fs::remove_file(&p).or_else(|_| std::fs::remove_dir(&p))
        } else if is_dir {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        };
        if let Err(e) = res {
            if e.kind() != std::io::ErrorKind::NotFound {
                failures.push(format!("{}: {e}", p.display()));
            }
        }
    }
    failures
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

impl ServerRuntime {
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

    /// Sends `Clean` to the configured output service, if any.
    fn clean_remote_output_service(
        &self,
        parsed: &ParsedCommandOptions,
        output_base: &Path,
    ) -> Result<(), String> {
        if zel_options::typed::CleanOptions::from_parsed(parsed)
            .remote_output_service
            .is_empty()
        {
            return Ok(());
        }
        let remote = crate::exec_phase::exec_config(parsed)?.remote;
        let Some(service) = remote.build_output_service()? else {
            return Ok(());
        };
        let output_base_id = remote
            .digest_fn
            .hash(output_base.to_string_lossy().as_bytes());
        let result = service.clean(&zel_proto::output_service::CleanRequest { output_base_id });
        service.close();
        result.map_err(|e| format!("Bazel output service Clean failed: {e}"))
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
        let clean_opts = zel_options::typed::CleanOptions::from_parsed(&parsed);
        let expunge = clean_opts.expunge;
        let r#async = clean_opts.r#async;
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
        // Local deletion failures (`OUTPUT_BASE_DELETE_FAILURE`); remote output service errors
        // are reported without this marker.
        let fail = |stderr: &mut Vec<u8>, msg: String| {
            self.clean_delete_failed.store(true, Ordering::SeqCst);
            writeln_bytes(stderr, &format!("ERROR: {msg}"));
            ExitCode::LOCAL_ENVIRONMENTAL_ERROR
        };

        // `clearCaches` + `WorkerModule.beforeCommand`: shut down persistent workers and clear caches.
        crate::exec_phase::shutdown_worker_pools(self.dirs.output_base.path_string());
        // Don't race background sandbox deletions (`_moved_trash_dir`) while removing the base.
        zel_sandbox::tree_deleter::wait_idle_shared();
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
        {
            let cache = &*self.action_cache;
            cache.clear();
        }
        // Remote-only outputs known from earlier builds belong to the outputs removed here.
        zel_remote::spawn_runner::clear_carried_remote_outputs();
        self.repo_resolver.invalidate_cache();
        self.invalidate_analysis_cache("clean command");
        *self
            .eval_memo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            (String::new(), Default::default(), false);

        // `--experimental_remote_output_service`: the service owns the output tree, so it must be
        // told to drop it (`BazelOutputService.Clean`) before local state is removed.
        if let Err(msg) = self.clean_remote_output_service(&parsed, &output_base) {
            writeln_bytes(stderr, &format!("ERROR: {msg}"));
            return ExitCode::LOCAL_ENVIRONMENTAL_ERROR;
        }

        let symlink_prefix = match clean_opts.symlink_prefix {
            Some(p) => p,
            None => format!("{}-", product_name()),
        };

        self.configure_watchfs(&parsed);
        if expunge && !r#async {
            self.skyframe.evaluator.clear();
            self.skyframe.reset_diff_awareness();
            // Delete the subdirectories first, keeping server directory intact until daemon shutdown
            zel_exec::clear_computed_digests();
            make_writable_tree(&output_base);
            let mut failures: Vec<String> = Vec::new();
            match std::fs::read_dir(&output_base) {
                Ok(rd) => {
                    for entry in rd {
                        let entry = match entry {
                            Ok(e) => e,
                            Err(e) => {
                                failures.push(format!("{}: {e}", output_base.display()));
                                continue;
                            }
                        };
                        let p = entry.path();
                        if p.file_name().map(|n| n == "server").unwrap_or(false) {
                            continue;
                        }
                        make_writable_tree(&p);
                        let is_dir = std::fs::symlink_metadata(&p)
                            .map(|m| m.is_dir())
                            .unwrap_or(false);
                        // Symlinks / junctions (e.g. `install`) are removed, never traversed.
                        let res = if zel_vfs::is_junction_or_symlink(&p) {
                            std::fs::remove_file(&p).or_else(|_| std::fs::remove_dir(&p))
                        } else if is_dir {
                            std::fs::remove_dir_all(&p)
                        } else {
                            std::fs::remove_file(&p)
                        };
                        if let Err(e) = res {
                            if e.kind() != std::io::ErrorKind::NotFound {
                                failures.push(format!("{}: {e}", p.display()));
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => failures.push(format!("{}: {e}", output_base.display())),
            }
            // The `server` directory is deleted too, except what must outlive the command (see
            // `delete_server_dir_contents`), so an undeletable entry is reported by this command
            // instead of being silently ignored when the daemon exits.
            // Only once everything else is gone: a failed expunge keeps the server running, and
            // it must still be findable (`command_port`, cookies).
            if failures.is_empty() {
                failures.extend(delete_server_dir_contents(&output_base.join("server")));
            }
            if !failures.is_empty() {
                // `CleanCommand`: OUTPUT_BASE_DELETE failure; the server keeps running.
                return fail(
                    stderr,
                    format!("Cannot delete output base: {}", failures.join("; ")),
                );
            }
        } else if expunge {
            self.skyframe.evaluator.clear();
            self.skyframe.reset_diff_awareness();
            // The move takes `server/server.pid.txt` with it: tell the PidFileWatcher this is an
            // intentional shutdown before it can notice the file is gone.
            self.shutdown_requested.store(true, Ordering::SeqCst);
            // The output base is going away: the daemon must not recreate it on shutdown.
            self.skip_action_cache_save.store(true, Ordering::SeqCst);
            match move_output_base_to_temp(&output_base) {
                Ok(tmp) => {
                    let real_tmp = std::fs::canonicalize(&tmp).unwrap_or_else(|_| tmp.clone());
                    writeln_bytes(
                        stderr,
                        &format!(
                            "INFO: Output base moved to {} for deletion",
                            real_tmp.display()
                        ),
                    );
                    // The daemon exits now whether or not the deletion helper starts: clients must
                    // wait for it so a following invocation never overlaps its cleanup.
                    *termination_expected = true;
                    let name = tmp
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if let Err(e) = spawn_deletion(tmp.parent().unwrap_or(Path::new("/")), &name) {
                        return fail(stderr, format!("{}: {e}", real_tmp.display()));
                    }
                }
                Err(e) => {
                    // Nothing moved: the server keeps running.
                    self.shutdown_requested.store(false, Ordering::SeqCst);
                    self.skip_action_cache_save.store(false, Ordering::SeqCst);
                    return fail(stderr, format!("{}: {e}", output_base.display()));
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_dir_cleanup_keeps_only_pid_file_and_reports_failures() {
        let base = std::env::temp_dir().join(format!("zel-clean-server-{}", std::process::id()));
        let server = base.join("server");
        std::fs::create_dir_all(server.join("sub")).unwrap();
        std::fs::write(server.join("sub/f"), "x").unwrap();
        std::fs::write(server.join("server.pid.txt"), "1").unwrap();
        std::fs::write(server.join("command_port"), "2").unwrap();
        assert!(delete_server_dir_contents(&server).is_empty());
        assert!(server.join("server.pid.txt").exists());
        assert!(!server.join("sub").exists());
        assert!(!server.join("command_port").exists());
        // A missing server dir is fine; an unreadable one (a file) is reported.
        assert!(delete_server_dir_contents(&base.join("none")).is_empty());
        std::fs::write(base.join("file"), "x").unwrap();
        assert_eq!(delete_server_dir_contents(&base.join("file")).len(), 1);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn server_dir_symlink_is_left_alone_and_its_target_untouched() {
        let base = std::env::temp_dir().join(format!("zel-clean-link-{}", std::process::id()));
        let target = base.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep"), "x").unwrap();
        let server = base.join("server");
        std::os::unix::fs::symlink(&target, &server).unwrap();
        assert!(delete_server_dir_contents(&server).is_empty());
        assert!(std::fs::symlink_metadata(&server).is_ok());
        assert!(target.join("keep").exists());
        std::fs::remove_dir_all(base).unwrap();
    }
}
