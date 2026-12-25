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

//! Output base layout and the execroot `SymlinkForest` (`buildtool/SymlinkForest.java`).
//!
//! ```text
//! <output_base>/
//!   action_cache/          CompactPersistentActionCache files
//!   bazel-workers/         persistent worker logs & execroots
//!   command.log            output of the last command (CommandLogModule)
//!   execroot/<workspace>/  the execroot: symlinks to every top-level workspace entry,
//!                          bazel-out/ (real directory), external/<repo> -> ../../external/<repo>
//!   external/              fetched external repositories
//!   install -> <install_base>
//!   java.log -> java.log.<host>.<user>.log.java.<date>.<pid>   (server log analog)
//!   sandbox/               sandbox directories (removed after a build unless --sandbox_debug)
//!   server/                server.pid.txt, request_cookie, response_cookie, server.info ...
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use zel_packages::lookup::IgnoredSubdirectories;
use zel_vfs::PathFragment;

/// `SymlinkForest.symlinkShouldBePlanted`: links not starting with `<product>-` (the output
/// convenience symlinks), not `external`, and not ignored via `.bazelignore` /
/// `REPO.bazel` `ignore_directories()`. `rel` is the path of the entry relative to the source
/// root.
pub fn symlink_should_be_planted(
    prefix: &str,
    ignored: &IgnoredSubdirectories,
    rel: &PathFragment,
) -> bool {
    let at_top = rel.segment_count() <= 1;
    if at_top && (rel.base_name().starts_with(prefix) || rel.base_name() == "external") {
        return false;
    }
    !ignored.is_ignored(rel)
}

/// Whether something strictly below `rel` is ignored, so a directory at `rel` has to be
/// re-created as a real directory (with per-child symlinks) instead of being linked wholesale.
pub fn has_ignored_below(ignored: &IgnoredSubdirectories, rel: &PathFragment) -> bool {
    if ignored
        .prefixes
        .iter()
        .any(|p| p.starts_with(rel) && p != rel)
    {
        return true;
    }
    let segs = rel.segments();
    ignored.patterns.iter().any(|pat| {
        let psegs: Vec<&str> = pat.split('/').collect();
        if psegs.len() <= segs.len() && !psegs.contains(&"**") {
            return false;
        }
        // The pattern could match something below `rel` if its leading segments match `rel`.
        let n = segs.len().min(psegs.len());
        let lead = &psegs[..n];
        match lead.iter().position(|p| *p == "**") {
            // Literal segments before the first `**` must still match `rel`.
            Some(k) => zel_packages::glob::path_matches(&lead[..k], &segs[..k]),
            None => zel_packages::glob::path_matches(lead, &segs[..n]),
        }
    })
}

/// Reads the ignore rules of `workspace`: `.bazelignore` (multi-segment entries included) and
/// `REPO.bazel` `ignore_directories()`. Read and parse errors are propagated.
pub fn read_ignored_subdirectories(workspace: &Path) -> io::Result<IgnoredSubdirectories> {
    let prefixes = match std::fs::read(workspace.join(".bazelignore")) {
        Ok(bytes) => zel_packages::lookup::parse_bazelignore_bytes(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            return Err(io::Error::new(
                e.kind(),
                format!("error reading .bazelignore: {e}"),
            ))
        }
    };
    let root = PathFragment::create(&workspace.to_string_lossy());
    let patterns =
        zel_packages::loader::parse_repo_file_checked(&zel_vfs::LocalFileSystem::default(), &root)
            .map_err(io::Error::other)?
            .map(|r| r.ignored_directories)
            .unwrap_or_default();
    Ok(IgnoredSubdirectories { prefixes, patterns })
}

/// `deleteTreesBelowNotPrefixed`: removes everything under `dir` whose name does not start with
/// `prefix`, without following symlinks.
pub fn delete_trees_below_not_prefixed(dir: &Path, prefix: &str) -> io::Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        if e.file_name().to_string_lossy().starts_with(prefix) {
            continue;
        }
        let p = e.path();
        let md = std::fs::symlink_metadata(&p)?;
        if zel_vfs::is_junction_or_symlink(&p) {
            zel_vfs::remove_junction_or_symlink(&p)?;
        } else if md.is_dir() {
            zel_sandbox::delete_tree(&p)?;
        } else {
            std::fs::remove_file(&p)?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn copy_tree_fallback(src: &Path, dst: &Path) -> io::Result<()> {
    let md = std::fs::metadata(src)?;
    if md.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_tree_fallback(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

/// `eagerlyPlantSymlinkForestSinglePackagePath`: replaces the execroot's contents by one symlink
/// per top-level entry of the source root. Returns the potentially case-conflicting base names
/// (lowercase) that were *not* planted.
/// `LocalOutputService.startBuild`: an `execroot/<ws>/bazel-out` that is a symlink or junction
/// (e.g. left by a remote output service) is replaced by a real directory so outputs are written
/// into the output base rather than through the link.
pub fn remove_stale_out_symlink(execroot: &Path) {
    let out = execroot.join("bazel-out");
    if zel_vfs::is_junction_or_symlink(&out) {
        let _ = zel_vfs::remove_junction_or_symlink(&out);
        // Restore the previous local outputs kept under `<output_base>/bazel-out`, if any.
        let local = execroot
            .parent()
            .and_then(|p| p.parent())
            .map(|ob| ob.join("bazel-out"));
        let _ = std::fs::create_dir_all(&out);
        if let Some(l) = local {
            // A real directory only (a saved symlink would just recreate the problem). If
            // renaming it whole fails, move its entries over one by one.
            let real = std::fs::symlink_metadata(&l).is_ok_and(|m| m.is_dir());
            if real {
                let _ = std::fs::remove_dir(&out);
                if std::fs::rename(&l, &out).is_err() {
                    let _ = std::fs::create_dir_all(&out);
                    if let Ok(rd) = std::fs::read_dir(&l) {
                        for e in rd.filter_map(std::result::Result::ok) {
                            let _ = std::fs::rename(e.path(), out.join(e.file_name()));
                        }
                    }
                }
            }
        }
    }
}

pub fn plant_symlink_forest(
    execroot: &Path,
    source_root: &Path,
    prefix: &str,
    ignored: &IgnoredSubdirectories,
) -> io::Result<BTreeSet<String>> {
    std::fs::create_dir_all(execroot)?;
    remove_stale_out_symlink(execroot);
    delete_trees_below_not_prefixed(execroot, prefix)?;
    let mut by_lower: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for e in std::fs::read_dir(source_root)? {
        let e = e?;
        by_lower
            .entry(e.file_name().to_string_lossy().to_lowercase())
            .or_default()
            .push(e.path());
    }
    let mut conflicts = BTreeSet::new();
    for (lower, targets) in by_lower {
        if targets.len() == 1 {
            let target = &targets[0];
            let base = target.file_name().unwrap().to_string_lossy().into_owned();
            let rel = PathFragment::create_for_os(&base, zel_vfs::OsPathPolicy::host());
            if symlink_should_be_planted(prefix, ignored, &rel) {
                plant_filtered(target, &execroot.join(&base), &rel, ignored)?;
            }
        } else {
            conflicts.insert(lower);
        }
    }
    Ok(conflicts)
}

/// Links `src` at `dest`; a directory with ignored entries below it becomes a real directory
/// whose non-ignored children are planted recursively (`SymlinkForest.plantSymlinkForestWithFullTraversal`).
fn plant_filtered(
    src: &Path,
    dest: &Path,
    rel: &PathFragment,
    ignored: &IgnoredSubdirectories,
) -> io::Result<()> {
    if src.is_dir() && has_ignored_below(ignored, rel) {
        std::fs::create_dir_all(dest)?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            let name = e.file_name();
            let child_rel =
                rel.get_relative_for_os(&name.to_string_lossy(), zel_vfs::OsPathPolicy::host());
            if ignored.is_ignored(&child_rel) {
                continue;
            }
            plant_filtered(&e.path(), &dest.join(&name), &child_rel, ignored)?;
        }
        return Ok(());
    }
    plant_source_link(src, dest)
}

/// Plants a merged forest, selecting each package from the first root containing its BUILD file.
pub fn plant_multi_root_symlink_forest(
    execroot: &Path,
    roots: &[PathBuf],
    prefix: &str,
    ignored: &IgnoredSubdirectories,
    required_sources: &[PathBuf],
) -> io::Result<()> {
    std::fs::create_dir_all(execroot)?;
    delete_trees_below_not_prefixed(execroot, prefix)?;
    let candidates: Vec<(usize, PathBuf)> = roots
        .iter()
        .enumerate()
        .filter(|(_, root)| root.is_dir())
        .map(|(i, root)| (i, root.clone()))
        .collect();
    plant_merged_directory(
        execroot,
        &candidates,
        None,
        (prefix, ignored),
        &PathFragment::empty(),
        &mut Vec::new(),
        &required_sources
            .iter()
            .map(|path| execroot.join(path))
            .collect::<Vec<_>>(),
    )
}

fn plant_merged_directory(
    dest: &Path,
    candidates: &[(usize, PathBuf)],
    inherited: Option<usize>,
    filter: (&str, &IgnoredSubdirectories),
    rel: &PathFragment,
    ancestors: &mut Vec<(usize, PathBuf)>,
    required_sources: &[PathBuf],
) -> io::Result<()> {
    let ancestor_count = ancestors.len();
    for (i, path) in candidates {
        let canonical = std::fs::canonicalize(path)?;
        if ancestors.contains(&(*i, canonical.clone())) {
            return Err(io::Error::other(format!(
                "symlink cycle while planting package path: {}",
                path.display()
            )));
        }
        ancestors.push((*i, canonical));
    }
    let owner = candidates
        .iter()
        .find(|(_, path)| path.join("BUILD.bazel").is_file() || path.join("BUILD").is_file())
        .map(|(i, _)| *i)
        .or(inherited);
    let mut entries: BTreeMap<std::ffi::OsString, Vec<(usize, PathBuf)>> = BTreeMap::new();
    for (i, dir) in candidates {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let entry_rel = rel.get_relative_for_os(
                &entry.file_name().to_string_lossy(),
                zel_vfs::OsPathPolicy::host(),
            );
            if !symlink_should_be_planted(filter.0, filter.1, &entry_rel) {
                continue;
            }
            entries
                .entry(entry.file_name())
                .or_default()
                .push((*i, entry.path()));
        }
    }
    for (name, paths) in entries {
        let child_rel =
            rel.get_relative_for_os(&name.to_string_lossy(), zel_vfs::OsPathPolicy::host());
        let mut directories = Vec::new();
        for (i, path) in &paths {
            if source_is_directory(path)? {
                directories.push((*i, path.clone()));
            }
        }
        let mut chosen = owner
            .and_then(|owner| paths.iter().find(|(i, _)| *i == owner))
            .or_else(|| if owner.is_none() { paths.first() } else { None });
        if let Some((_, path)) = chosen {
            if !source_is_directory(path)? {
                let target = dest.join(&name);
                let needs_directory = !directories.is_empty()
                    && required_sources
                        .iter()
                        .any(|source| source != &target && source.starts_with(&target));
                if needs_directory {
                    if required_sources.contains(&target) {
                        return Err(io::Error::other(format!(
                            "source file and nested package conflict at {}",
                            target.display()
                        )));
                    }
                    chosen = None;
                } else {
                    plant_source_link(path, &target)?;
                    continue;
                }
            }
        }
        if directories.is_empty() {
            if let Some((_, path)) = chosen {
                plant_source_link(path, &dest.join(name))?;
            }
        } else if directories.len() == 1
            && !has_ignored_below(filter.1, &child_rel)
            && (owner.is_none()
                || chosen.is_some()
                || directories[0].1.join("BUILD").is_file()
                || directories[0].1.join("BUILD.bazel").is_file())
        {
            plant_source_link(&directories[0].1, &dest.join(name))?;
        } else {
            let child = dest.join(name);
            std::fs::create_dir_all(&child)?;
            plant_merged_directory(
                &child,
                &directories,
                owner,
                filter,
                &child_rel,
                ancestors,
                required_sources,
            )?;
        }
    }
    ancestors.truncate(ancestor_count);
    Ok(())
}

fn source_is_directory(path: &Path) -> io::Result<bool> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.is_symlink() {
        match std::fs::metadata(path) {
            Ok(metadata) => Ok(metadata.is_dir()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    } else {
        Ok(metadata.is_dir())
    }
}

fn plant_source_link(source: &Path, dest: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(source, dest)
    }
    #[cfg(not(unix))]
    {
        if source.is_dir() {
            zel_vfs::create_directory_junction_or_symlink(source, dest)
                .or_else(|_| copy_tree_fallback(source, dest))
        } else {
            copy_tree_fallback(source, dest)
        }
    }
}

/// `plantSingleSymlinkForExternalRepo`: `execroot/external/<repo>` → `<output_base>/external/<repo>`
/// (or `execroot/../<repo>` → `<output_base>/external/<repo>` when
/// `--experimental_sibling_repository_layout` is enabled) for every fetched repository directory.
pub fn plant_external_repo_links(execroot: &Path, output_base: &Path) -> io::Result<Vec<PathBuf>> {
    plant_external_repo_links_with_layout(execroot, output_base, false)
}

pub fn plant_external_repo_links_with_layout(
    execroot: &Path,
    output_base: &Path,
    sibling_repository_layout: bool,
) -> io::Result<Vec<PathBuf>> {
    let ext = output_base.join("external");
    let mut planted = Vec::new();
    let execroot_name = execroot.file_name();
    if sibling_repository_layout {
        let link_parent = execroot.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "execroot has no parent directory",
            )
        })?;
        std::fs::create_dir_all(link_parent)?;
        if let Ok(entries) = std::fs::read_dir(link_parent) {
            for e in entries.flatten() {
                let fname = e.file_name();
                if Some(fname.as_os_str()) == execroot_name || fname == "bazel-out" {
                    continue;
                }
                let p = e.path();
                if zel_vfs::is_junction_or_symlink(&p) {
                    let _ = zel_vfs::remove_junction_or_symlink(&p);
                }
            }
        }
    }
    let Ok(rd) = std::fs::read_dir(&ext) else {
        return Ok(planted);
    };
    let mut names: Vec<String> = rd
        .filter_map(std::result::Result::ok)
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('@') && !n.starts_with('.'))
        .collect();
    names.sort();
    if names.is_empty() {
        return Ok(planted);
    }
    let link_dir = if sibling_repository_layout {
        execroot.parent().unwrap().to_path_buf()
    } else {
        let d = execroot.join("external");
        std::fs::create_dir_all(&d)?;
        d
    };
    for n in names {
        if sibling_repository_layout
            && (execroot_name == Some(std::ffi::OsStr::new(&n)) || n == "bazel-out")
        {
            continue;
        }
        let link = link_dir.join(&n);
        if std::fs::symlink_metadata(&link).is_ok() {
            continue;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(ext.join(&n), &link)?;
        #[cfg(not(unix))]
        {
            let target = ext.join(&n);
            zel_vfs::create_directory_junction_or_symlink(&target, &link)
                .or_else(|_| copy_tree_fallback(&target, &link))?;
        }
        planted.push(link);
    }
    Ok(planted)
}

static BZLMOD_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

thread_local! {
    /// The value set by the last command that ran on this thread. Commands that run concurrently
    /// (in-process tests) with different `--enable_bzlmod` values must not change the execroot
    /// name under each other mid-command.
    static BZLMOD_ENABLED_HERE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Records `--enable_bzlmod` of the running command (affects the execroot directory name).
pub fn set_bzlmod_enabled(v: bool) {
    BZLMOD_ENABLED.store(v, std::sync::atomic::Ordering::SeqCst);
    BZLMOD_ENABLED_HERE.with(|c| c.set(Some(v)));
}

pub fn bzlmod_enabled() -> bool {
    BZLMOD_ENABLED_HERE
        .with(std::cell::Cell::get)
        .unwrap_or_else(|| BZLMOD_ENABLED.load(std::sync::atomic::Ordering::SeqCst))
}

/// Unix time at which this server process first asked (used in the server log file name).
pub fn server_start_secs() -> u64 {
    static START: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *START.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    })
}

/// Name of the main repository's execroot directory. With Bzlmod (the default) this is `_main`;
/// without it, the name from `workspace(name = "...")` in `WORKSPACE`/`WORKSPACE.bazel`, or
/// `__main__` (`WorkspaceFileValue` default).
pub fn execroot_workspace_name(workspace_dir: &Path, bzlmod_enabled: bool) -> String {
    if bzlmod_enabled {
        return "_main".to_string();
    }
    for f in ["WORKSPACE.bazel", "WORKSPACE"] {
        if let Ok(text) = std::fs::read_to_string(workspace_dir.join(f)) {
            if let Some(n) = parse_workspace_name(&text) {
                return n;
            }
            break;
        }
    }
    "__main__".to_string()
}

/// Finds `workspace(name = "x")` (outside comments) in a WORKSPACE file.
pub fn parse_workspace_name(text: &str) -> Option<String> {
    let cleaned: String = text
        .lines()
        .map(|l| match l.find('#') {
            Some(i) => &l[..i],
            None => l,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut idx = 0;
    while let Some(p) = cleaned[idx..].find("workspace(") {
        let start = idx + p;
        // Must not be a suffix of another identifier (e.g. `local_workspace(`).
        let before_ok = start == 0
            || !cleaned[..start]
                .chars()
                .last()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
        if before_ok {
            let rest = &cleaned[start + "workspace(".len()..];
            let end = rest.find(')')?;
            let args = &rest[..end];
            for part in args.split(',') {
                let part = part.trim();
                if let Some(v) = part.strip_prefix("name") {
                    let v = v.trim_start().strip_prefix('=')?.trim();
                    let v = v.trim_matches(|c| c == '"' || c == '\'');
                    return Some(v.to_string());
                }
            }
            return None;
        }
        idx = start + 1;
    }
    None
}

/// Creates the standard output base directories and the `install` symlink.
pub fn ensure_output_base_layout(
    output_base: &Path,
    install_base: Option<&Path>,
) -> io::Result<()> {
    for d in ["execroot", "external", "server", "action_cache"] {
        std::fs::create_dir_all(output_base.join(d))?;
    }
    // `BlazeDirectories`: the execroot base is marked so convenience symlinks left behind by an
    // earlier output base are still recognized (`ProcessPackageDirectory.isInExecRoot`).
    let marker = output_base.join("execroot").join("DO_NOT_BUILD_HERE");
    if !marker.exists() {
        std::fs::write(&marker, b"")?;
    }
    if let Some(ib) = install_base {
        // The install base exists in real Bazel (the client extracts the embedded binaries and
        // tools there); keep the link from dangling so tools can be installed into it.
        let _ = std::fs::create_dir_all(ib);
        let link = output_base.join("install");
        if !zel_vfs::junction_or_symlink_points_to(&link, ib) {
            let _ = zel_vfs::remove_junction_or_symlink(&link);
            zel_vfs::create_directory_junction_or_symlink(ib, &link)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
extern "C" {
    fn gethostname(name: *mut u8, len: usize) -> i32;
    fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
}

#[cfg(unix)]
#[repr(C)]
struct Tm {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
    tm_gmtoff: i64,
    tm_zone: *const u8,
}

pub fn hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: valid buffer of the stated length.
        let rc = unsafe { gethostname(buf.as_mut_ptr(), buf.len()) };
        if rc != 0 {
            return "localhost".into();
        }
        let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        let raw = String::from_utf8_lossy(&buf[..end]);
        raw.split('.')
            .next()
            .unwrap_or("localhost")
            .to_ascii_lowercase()
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMPUTERNAME")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "localhost".into())
            .to_ascii_lowercase()
    }
}

pub fn local_civil_from_unix(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    #[cfg(unix)]
    unsafe {
        let t = secs as i64;
        let mut tm: Tm = std::mem::zeroed();
        if !localtime_r(&t, &mut tm).is_null() {
            return (
                (tm.tm_year + 1900) as i64,
                (tm.tm_mon + 1) as u32,
                tm.tm_mday as u32,
                tm.tm_hour as u32,
                tm.tm_min as u32,
                tm.tm_sec as u32,
            );
        }
    }
    civil_from_unix(secs)
}

/// `CommandLogModule`: `<output_base>/command.log` holds the output of the last command.
pub fn write_command_log(output_base: &Path, stdout: &[u8], stderr: &[u8]) -> io::Result<()> {
    let mut data = Vec::with_capacity(stdout.len() + stderr.len());
    data.extend_from_slice(stderr);
    data.extend_from_slice(stdout);
    std::fs::write(output_base.join("command.log"), data)
}

/// The server log analog of `java.log`: a per-server log file
/// `java.log.<host>.<user>.log.java.<date>.<pid>` with `java.log` as a symlink to it. Returns the
/// file path; `line` is appended (one `Ymmdd ...` style line per event).
pub fn append_server_log(
    output_base: &Path,
    pid: u32,
    started_secs: u64,
    line: &str,
) -> io::Result<PathBuf> {
    append_server_log_with_limits(
        output_base,
        pid,
        started_secs,
        line,
        SERVER_LOG_ROTATE_LIMIT_BYTES,
        SERVER_LOG_TOTAL_LIMIT_BYTES,
    )
}

/// `SimpleLogHandler` `rotate_limit_bytes` from Bazel's `logging.properties`.
pub const SERVER_LOG_ROTATE_LIMIT_BYTES: u64 = 1_048_576;
/// `SimpleLogHandler` `total_limit_bytes` from Bazel's `logging.properties`.
pub const SERVER_LOG_TOTAL_LIMIT_BYTES: u64 = 10_485_760;

/// `SimpleLogHandler`: once the current log file reaches `rotate_limit` bytes a new file is
/// started (its name carries the rotation time), and the oldest sibling logs are deleted so the
/// total stays under `total_limit` (0 = unlimited). A failure to (re)point the `java.log`
/// symlink is not fatal: the line is still written.
pub fn append_server_log_with_limits(
    output_base: &Path,
    pid: u32,
    started_secs: u64,
    line: &str,
    rotate_limit: u64,
    total_limit: u64,
) -> io::Result<PathBuf> {
    use std::io::Write;
    // Appends from several threads must agree on the current file and never prune each
    // other's live log.
    static LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOG_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let user = std::env::var("USER").unwrap_or_else(|_| "unknown".into());
    let prefix = format!("java.log.{}.{user}.log.java.", hostname());
    let suffix = format!(".{pid}");
    let name_at = |secs: u64| {
        let (y, mo, d, h, mi, s) = local_civil_from_unix(secs);
        format!("{prefix}{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}{suffix}")
    };
    // The current log is this process's newest file (names sort by time), found by scanning
    // rather than through the `java.log` link, which may be a copy or fail to be created.
    let mut ours: Vec<String> = std::fs::read_dir(output_base)
        .map(|rd| {
            rd.filter_map(std::result::Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                // Files older than this server's start belong to an earlier process that
                // happened to have the same pid.
                .filter(|n| {
                    n.starts_with(&prefix)
                        && n.ends_with(&suffix)
                        && n.as_str() >= name_at(started_secs).as_str()
                })
                .collect()
        })
        .unwrap_or_default();
    ours.sort();
    let first_write = ours.is_empty();
    let mut rotated = false;
    let name = match ours.last() {
        None => name_at(started_secs),
        Some(cur) => {
            let size = std::fs::metadata(output_base.join(cur))
                .map(|m| m.len())
                .unwrap_or(0);
            if rotate_limit > 0 && size >= rotate_limit {
                let mut secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(started_secs)
                    .max(started_secs);
                // Never reuse an existing (or older) name: bump past the current file.
                let mut candidate = name_at(secs);
                while candidate.as_str() <= cur.as_str() || output_base.join(&candidate).exists() {
                    secs += 1;
                    candidate = name_at(secs);
                }
                rotated = true;
                candidate
            } else {
                cur.clone()
            }
        }
    };
    let file = output_base.join(&name);
    let link = output_base.join("java.log");
    if std::fs::read_link(&link).ok().as_deref() != Some(Path::new(&name)) {
        let _ = std::fs::remove_file(&link);
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(&name, &link);
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)?;
    writeln!(f, "{line}")?;
    #[cfg(not(unix))]
    {
        drop(f);
        let _ = std::fs::copy(&file, &link);
    }
    // `SimpleLogHandler` scans when a handler opens (a new server process) and on rotation.
    if total_limit > 0 && (rotated || first_write) {
        prune_server_logs(output_base, &prefix, &name, total_limit);
    }
    Ok(file)
}

/// Deletes the oldest server logs (by modification time) until the total size of all
/// `prefix*` files is within `total_limit`; `keep` is never deleted.
fn prune_server_logs(output_base: &Path, prefix: &str, keep: &str, total_limit: u64) {
    let Ok(rd) = std::fs::read_dir(output_base) else {
        return;
    };
    let mut logs: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .filter_map(std::result::Result::ok)
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with(prefix) && n != keep
        })
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            m.is_file().then(|| {
                (
                    m.modified().unwrap_or(std::time::UNIX_EPOCH),
                    m.len(),
                    e.path(),
                )
            })
        })
        .collect();
    let kept = std::fs::metadata(output_base.join(keep))
        .map(|m| m.len())
        .unwrap_or(0);
    let mut total = kept + logs.iter().map(|l| l.1).sum::<u64>();
    logs.sort();
    for (_, len, path) in logs {
        if total <= total_limit {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
        }
    }
}

/// UTC civil time from a unix timestamp (Howard Hinnant's algorithm).
pub fn civil_from_unix(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (
        y,
        m,
        d,
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ign(prefixes: &[&str], patterns: &[&str]) -> IgnoredSubdirectories {
        IgnoredSubdirectories {
            prefixes: prefixes.iter().map(|p| PathFragment::create(p)).collect(),
            patterns: patterns
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
        }
    }

    #[test]
    fn forest_honors_nested_ignores_and_patterns() {
        let root = tmp("nested");
        let ws = root.join("ws");
        let er = root.join("ob/execroot/_main");
        for d in ["a/keep", "a/drop/x", "gen/out", "gen2/out", "b"] {
            std::fs::create_dir_all(ws.join(d)).unwrap();
        }
        std::fs::write(ws.join("a/f.txt"), "f").unwrap();
        plant_symlink_forest(&er, &ws, "bazel-", &ign(&["a/drop"], &["gen/**"])).unwrap();
        assert!(
            !zel_vfs::is_junction_or_symlink(&er.join("a")),
            "a is a real dir"
        );
        assert!(er.join("a/keep").exists());
        assert!(er.join("a/f.txt").exists());
        assert!(!er.join("a/drop").exists());
        assert!(!er.join("gen/out").exists());
        assert!(er.join("gen2/out").exists());
        assert!(er.join("b").exists());
        assert!(!has_ignored_below(
            &ign(&[], &["other/**/drop"]),
            &PathFragment::create("a")
        ));
        assert!(has_ignored_below(
            &ign(&[], &["a/**/drop"]),
            &PathFragment::create("a")
        ));
        // `.` ignores everything.
        plant_symlink_forest(&er, &ws, "bazel-", &ign(&["."], &[])).unwrap();
        assert!(!er.join("b").exists());
        // Custom product prefix keeps `foo-*` entries untouched.
        std::fs::create_dir_all(ws.join("foo-out")).unwrap();
        plant_symlink_forest(&er, &ws, "foo-", &IgnoredSubdirectories::default()).unwrap();
        assert!(!er.join("foo-out").exists());
        assert!(er.join("b").exists());
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zel-layout-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    #[test]
    fn forest_links_top_level_entries_and_keeps_output_dirs() {
        let root = tmp("forest");
        let ws = root.join("ws");
        let er = root.join("ob/execroot/_main");
        std::fs::create_dir_all(ws.join("pkg")).unwrap();
        std::fs::write(ws.join("pkg/a.txt"), "a").unwrap();
        std::fs::write(ws.join("MODULE.bazel"), "").unwrap();
        std::fs::create_dir_all(ws.join("external")).unwrap();
        std::fs::create_dir_all(ws.join("skipme")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/nonexistent", ws.join("bazel-out")).unwrap();
        // Pre-existing execroot content: stale link removed, bazel-out kept.
        std::fs::create_dir_all(er.join("bazel-out/k8-fastbuild/bin")).unwrap();
        std::fs::write(er.join("bazel-out/k8-fastbuild/bin/keep"), "k").unwrap();
        std::fs::create_dir_all(er.join("stale_dir")).unwrap();
        let c = plant_symlink_forest(&er, &ws, "bazel-", &ign(&["skipme"], &[])).unwrap();
        assert!(c.is_empty());
        // A stale symlinked execroot bazel-out is replaced by a real directory.
        #[cfg(unix)]
        {
            std::fs::remove_dir_all(er.join("bazel-out")).unwrap();
            std::os::unix::fs::symlink("/nonexistent", er.join("bazel-out")).unwrap();
            // Local outputs kept under the output base are restored in place.
            std::fs::create_dir_all(root.join("ob/bazel-out/k8-fastbuild")).unwrap();
            plant_symlink_forest(&er, &ws, "bazel-", &ign(&["skipme"], &[])).unwrap();
            assert!(std::fs::symlink_metadata(er.join("bazel-out"))
                .unwrap()
                .is_dir());
            assert!(er.join("bazel-out/k8-fastbuild").is_dir());
            std::fs::create_dir_all(er.join("bazel-out/k8-fastbuild/bin")).unwrap();
            std::fs::write(er.join("bazel-out/k8-fastbuild/bin/keep"), "k").unwrap();
        }
        assert_eq!(std::fs::read_to_string(er.join("pkg/a.txt")).unwrap(), "a");
        assert!(zel_vfs::is_junction_or_symlink(&er.join("pkg")));
        assert!(er.join("MODULE.bazel").exists());
        assert!(!er.join("external").exists(), "external/ is never linked");
        assert!(
            !er.join("skipme").exists(),
            ".bazelignore'd dir is not linked"
        );
        assert!(!er.join("stale_dir").exists(), "stale entries are deleted");
        assert!(
            er.join("bazel-out/k8-fastbuild/bin/keep").exists(),
            "bazel-* kept"
        );
        assert!(
            std::fs::symlink_metadata(er.join("bazel-out"))
                .unwrap()
                .is_dir(),
            "bazel-out stays a real dir"
        );

        // Re-planting (or calling `delete_trees_below_not_prefixed`) unlinks existing directory
        // junctions/symlinks without deleting the target workspace directory's contents.
        delete_trees_below_not_prefixed(&er, "bazel-").unwrap();
        assert!(!er.join("pkg").exists());
        assert_eq!(
            std::fs::read_to_string(ws.join("pkg/a.txt")).unwrap(),
            "a",
            "source directory behind execroot link/junction must survive cleanup"
        );
    }

    #[test]
    fn multi_root_forest_uses_package_owner_and_nested_packages() {
        let root = tmp("multi-root-forest");
        let first = root.join("first");
        let second = root.join("second");
        let er = root.join("execroot");
        for dir in [first.join("pkg"), second.join("pkg/child")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(first.join("pkg/BUILD"), "").unwrap();
        std::fs::write(first.join("pkg/file"), "first").unwrap();
        std::fs::write(second.join("pkg/file"), "wrong").unwrap();
        std::fs::write(second.join("pkg/child/BUILD"), "").unwrap();
        std::fs::write(second.join("pkg/child/file"), "second").unwrap();
        plant_multi_root_symlink_forest(
            &er,
            &[first, second],
            "bazel-",
            &IgnoredSubdirectories::default(),
            &[],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(er.join("pkg/file")).unwrap(),
            "first"
        );
        assert_eq!(
            std::fs::read_to_string(er.join("pkg/child/file")).unwrap(),
            "second"
        );
    }

    #[cfg(unix)]
    #[test]
    fn multi_root_forest_merges_symlinked_directories() {
        let root = tmp("multi-root-symlink");
        let first = root.join("first");
        let second = root.join("second");
        let actual = root.join("actual");
        let er = root.join("execroot");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&actual).unwrap();
        std::fs::create_dir_all(second.join("pkg/child")).unwrap();
        std::os::unix::fs::symlink(&actual, first.join("pkg")).unwrap();
        std::fs::write(actual.join("BUILD"), "").unwrap();
        std::fs::write(actual.join("file"), "first").unwrap();
        std::fs::write(second.join("pkg/child/BUILD"), "").unwrap();
        std::fs::write(second.join("pkg/child/file"), "second").unwrap();
        plant_multi_root_symlink_forest(
            &er,
            &[first, second],
            "bazel-",
            &IgnoredSubdirectories::default(),
            &[],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(er.join("pkg/file")).unwrap(),
            "first"
        );
        assert_eq!(
            std::fs::read_to_string(er.join("pkg/child/file")).unwrap(),
            "second"
        );
    }

    #[cfg(unix)]
    #[test]
    fn multi_root_forest_reports_overlapping_symlink_cycles() {
        let root = tmp("multi-root-cycle");
        let first = root.join("first");
        let second = root.join("second");
        std::fs::create_dir_all(first.join("pkg")).unwrap();
        std::fs::create_dir_all(second.join("pkg/loop")).unwrap();
        std::fs::write(first.join("pkg/BUILD"), "").unwrap();
        std::os::unix::fs::symlink(".", first.join("pkg/loop")).unwrap();
        let error = plant_multi_root_symlink_forest(
            &root.join("execroot"),
            &[first, second],
            "bazel-",
            &IgnoredSubdirectories::default(),
            &[],
        )
        .unwrap_err();
        assert!(error.to_string().contains("symlink cycle"));
    }

    #[test]
    fn multi_root_forest_selects_required_nested_package_over_owner_file() {
        let root = tmp("multi-root-collision");
        let first = root.join("first");
        let second = root.join("second");
        let er = root.join("execroot");
        std::fs::create_dir_all(first.join("pkg")).unwrap();
        std::fs::create_dir_all(second.join("pkg/child")).unwrap();
        std::fs::write(first.join("pkg/BUILD"), "").unwrap();
        std::fs::write(first.join("pkg/child"), "owner").unwrap();
        std::fs::write(second.join("pkg/child/BUILD"), "").unwrap();
        std::fs::write(second.join("pkg/child/input"), "nested").unwrap();
        let roots = [first, second];
        let nested = PathBuf::from("pkg/child/input");
        plant_multi_root_symlink_forest(
            &er,
            &roots,
            "bazel-",
            &IgnoredSubdirectories::default(),
            std::slice::from_ref(&nested),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(er.join(&nested)).unwrap(), "nested");
        let owner = PathBuf::from("pkg/child");
        plant_multi_root_symlink_forest(
            &er,
            &roots,
            "bazel-",
            &IgnoredSubdirectories::default(),
            std::slice::from_ref(&owner),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(er.join(&owner)).unwrap(), "owner");
        let err = plant_multi_root_symlink_forest(
            &er,
            &roots,
            "bazel-",
            &IgnoredSubdirectories::default(),
            &[owner, nested],
        )
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("source file and nested package conflict"));
    }

    #[test]
    fn bazelignore_and_external_links() {
        let root = tmp("ext");
        std::fs::write(
            root.join(".bazelignore"),
            "# c\nnode_modules\n./vendor/\nnested/dir\n\n",
        )
        .unwrap();
        let ig = read_ignored_subdirectories(&root).unwrap();
        assert_eq!(
            ig.prefixes,
            [
                PathFragment::create("node_modules"),
                PathFragment::create("vendor"),
                PathFragment::create("nested/dir")
            ]
        );
        let ob = root.join("ob");
        std::fs::create_dir_all(ob.join("external/rules_x+")).unwrap();
        std::fs::create_dir_all(ob.join("external/@bazel_tools.marker")).unwrap();
        std::fs::write(ob.join("external/rules_x+.marker"), "").unwrap();
        let er = ob.join("execroot/_main");
        std::fs::create_dir_all(&er).unwrap();
        let planted = plant_external_repo_links(&er, &ob).unwrap();
        assert_eq!(planted, [er.join("external/rules_x+")]);
        assert!(er.join("external/rules_x+").exists());
        assert!(
            plant_external_repo_links(&er, &ob).unwrap().is_empty(),
            "idempotent"
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink(ob.join("external"), ob.join("execroot/stale_repo+")).unwrap();
        std::fs::create_dir_all(ob.join("execroot/bazel-out/keep")).unwrap();
        std::fs::create_dir_all(ob.join("execroot/real_dir")).unwrap();
        let sib_planted = plant_external_repo_links_with_layout(&er, &ob, true).unwrap();
        assert_eq!(sib_planted, [ob.join("execroot/rules_x+")]);
        assert!(ob.join("execroot/rules_x+").exists());
        assert!(!ob.join("execroot/stale_repo+").exists());
        assert!(er.is_dir(), "_main execroot preserved");
        assert!(
            ob.join("execroot/bazel-out/keep").is_dir(),
            "bazel-out preserved"
        );
        assert!(
            ob.join("execroot/real_dir").is_dir(),
            "real directory preserved"
        );
    }

    #[test]
    fn workspace_name_resolution() {
        let d = tmp("wsn");
        assert_eq!(execroot_workspace_name(&d, true), "_main");
        assert_eq!(execroot_workspace_name(&d, false), "__main__");
        std::fs::write(d.join("WORKSPACE"), "# workspace(name = \"commented\")\nload(\"x\", \"y\")\nworkspace(\n    name = \"my_ws\",\n)\n").unwrap();
        assert_eq!(execroot_workspace_name(&d, false), "my_ws");
        std::fs::write(
            d.join("WORKSPACE.bazel"),
            "local_workspace(name = \"no\")\nworkspace(name='single')",
        )
        .unwrap();
        assert_eq!(execroot_workspace_name(&d, false), "single");
        assert_eq!(execroot_workspace_name(&d, true), "_main");
        assert_eq!(parse_workspace_name("workspace()"), None);
    }

    #[test]
    fn output_base_layout_command_log_and_server_log() {
        let root = tmp("ob");
        let ob = root.join("ob");
        let ib = root.join("install_base");
        std::fs::create_dir_all(&ib).unwrap();
        ensure_output_base_layout(&ob, Some(&ib)).unwrap();
        for d in ["execroot", "external", "server", "action_cache"] {
            assert!(ob.join(d).is_dir(), "{d}");
        }
        let install_link = ob.join("install");
        assert!(zel_vfs::junction_or_symlink_points_to(&install_link, &ib));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Making `ob` read-only proves a repeat `ensure_output_base_layout` with the same
            // `install_base` leaves `ob/install` untouched rather than unlinking & recreating it.
            std::fs::set_permissions(&ob, std::fs::Permissions::from_mode(0o555)).unwrap();
            ensure_output_base_layout(&ob, Some(&ib)).unwrap();
            std::fs::set_permissions(&ob, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(not(unix))]
        {
            let created_before = std::fs::symlink_metadata(&install_link)
                .unwrap()
                .created()
                .ok();
            std::thread::sleep(std::time::Duration::from_millis(30));
            ensure_output_base_layout(&ob, Some(&ib)).unwrap();
            let created_after = std::fs::symlink_metadata(&install_link)
                .unwrap()
                .created()
                .ok();
            if let (Some(b), Some(a)) = (created_before, created_after) {
                assert_eq!(b, a, "matching install junction must not be recreated");
            }
        }
        // Changing `install_base` replaces the stale `install` link/junction.
        let ib2 = root.join("install_base_v2");
        std::fs::create_dir_all(&ib2).unwrap();
        ensure_output_base_layout(&ob, Some(&ib2)).unwrap();
        assert!(zel_vfs::junction_or_symlink_points_to(&install_link, &ib2));
        assert!(!zel_vfs::junction_or_symlink_points_to(&install_link, &ib));
        ensure_output_base_layout(&ob, Some(&ib)).unwrap();
        assert!(zel_vfs::junction_or_symlink_points_to(&install_link, &ib));
        write_command_log(&ob, b"out\n", b"err\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(ob.join("command.log")).unwrap(),
            "err\nout\n"
        );
        let f = append_server_log(&ob, 4242, 1_700_000_000, "I command: build").unwrap();
        let f2 = append_server_log(&ob, 4242, 1_700_000_000, "I command: test").unwrap();
        assert_eq!(f, f2);
        assert!(f
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("java.log."));
        let s = f.file_name().unwrap().to_string_lossy();
        assert!(s.contains(".log.java.20231114-") && s.ends_with(".4242"));
        assert_eq!(
            std::fs::read_to_string(ob.join("java.log")).unwrap(),
            "I command: build\nI command: test\n"
        );
        assert_eq!(civil_from_unix(0), (1970, 1, 1, 0, 0, 0));
    }

    #[test]
    fn server_log_restart_prunes_and_rotation_never_reuses_names() {
        let root = tmp("server-log-restart");
        let ob = root.as_path();
        let line = "x".repeat(99);
        for _ in 0..30 {
            append_server_log_with_limits(ob, 1, 1_700_000_000, &line, 200, 0).unwrap();
        }
        let before = std::fs::read_dir(ob).unwrap().count();
        // Every rotation produced a distinct file; no line was lost to a reused name.
        let total_lines: usize = std::fs::read_dir(ob)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".1"))
            .map(|e| std::fs::read_to_string(e.path()).unwrap().lines().count())
            .sum();
        assert_eq!(total_lines, 30);
        // A restarted server (new pid) prunes the old logs on its first write.
        append_server_log_with_limits(ob, 2, 1_700_000_100, &line, 200, 500).unwrap();
        let after = std::fs::read_dir(ob).unwrap().count();
        assert!(after < before, "{after} < {before}");
    }

    #[test]
    fn server_log_ignores_leftovers_from_an_earlier_process_with_same_pid() {
        let root = tmp("server-log-pid-reuse");
        let ob = root.as_path();
        let old = append_server_log_with_limits(ob, 9, 1_700_000_000, "old", 0, 0).unwrap();
        let new = append_server_log_with_limits(ob, 9, 1_700_005_000, "new", 0, 0).unwrap();
        assert_ne!(old, new);
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "old\n");
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "new\n");
    }

    #[test]
    fn server_log_rotates_and_prunes_oldest() {
        let tmp_root = tmp("server-log-rotate");
        let ob = tmp_root.as_path();
        let line = "x".repeat(99);
        let first = append_server_log_with_limits(ob, 7, 1_700_000_000, &line, 300, 1000).unwrap();
        let mut last = first.clone();
        for _ in 0..40 {
            last = append_server_log_with_limits(ob, 7, 1_700_000_000, &line, 300, 1000).unwrap();
        }
        // Rotation moved on to a newer file and java.log follows it.
        assert_ne!(first, last);
        #[cfg(unix)]
        assert_eq!(
            std::fs::read_link(ob.join("java.log")).unwrap(),
            Path::new(last.file_name().unwrap())
        );
        // The total stays bounded (the current file is always kept).
        let total: u64 = std::fs::read_dir(ob)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("java.log."))
            .map(|e| e.metadata().unwrap().len())
            .sum();
        assert!(total <= 1000 + 300, "total {total}");
    }
}
