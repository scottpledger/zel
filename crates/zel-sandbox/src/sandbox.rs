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

//! Sandboxed spawn runners: `ProcessWrapperSandboxedSpawnRunner` and
//! `DarwinSandboxedSpawnRunner` (both on top of `SymlinkedSandboxedSpawn`), plus the sandbox
//! base directory handling of `SandboxModule` (`<output_base>/sandbox`, `--sandbox_base`,
//! cleanup after the build unless `--sandbox_debug`).

use crate::process_wrapper::{
    self, CancelFlag, CommandLineBuilder as PwCommandLineBuilder, ProcessWrapperOptions,
    Termination,
};
use crate::{
    cancelled_error, delete_tree, ExecHooks, ExpandedInput, HierarchicalPath, RunfilesTreeUpdater,
    Spawn, SpawnResult, SpawnStatus, DEFAULT_KILL_DELAY_MS,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use zel_vfs::typed_paths::ExecPath;
use zel_vfs::PathFragment;

/// `SandboxOptions` (the subset that affects Unix runners).
#[derive(Debug, Clone)]
pub struct SandboxOptions {
    pub debug: bool,
    /// `--sandbox_base` (empty = `<output_base>/sandbox`).
    pub base: String,
    pub writable_paths: Vec<String>,
    pub block_paths: Vec<String>,
    pub tmpfs_paths: Vec<String>,
    /// (source, target) from `--sandbox_add_mount_pair`.
    pub mount_pairs: Vec<(String, String)>,
    pub default_allow_network: bool,
    /// `SandboxHelpers.shouldAllowNetwork`: true when `--test_arg=--wrapper_script_flag=--debug`
    /// is set; overrides the `block-network` execution tag for every spawn.
    pub force_allow_network: bool,
    /// `--experimental_sandbox_async_tree_delete_idle_threads`: 0 deletes sandboxes synchronously;
    /// otherwise they are moved into `_moved_trash_dir` and deleted in the background.
    pub async_tree_delete_idle_threads: usize,
    /// `SandboxOptions.getLimits()`: `--experimental_sandbox_memory_limit_mb` (as `memory`, in MB)
    /// overlaid with the `--experimental_sandbox_limits` assignments (`cpu` in cores, `memory`
    /// in MB). Applied to Linux sandboxes through cgroups.
    pub limits: BTreeMap<String, f64>,
    /// `--experimental_sandbox_enforce_resources_regexp`: spawns whose mnemonic fully matches have their
    /// requested resources enforced as cgroup limits, overriding `limits` (Java regex; empty matches nothing
    /// useful, as in Bazel).
    pub enforce_resources_regexp: String,
    /// `--incompatible_use_new_cgroup_implementation` (default true).
    pub use_new_cgroup_implementation: bool,
    pub fake_hostname: bool,
    pub fake_username: bool,
    pub explicit_pseudoterminal: bool,
    pub use_hermetic_linux_sandbox: bool,
    /// `--reuse_sandbox_directories`: stash finished sandboxes (per mnemonic) and incrementally
    /// update them for the next spawn instead of deleting and rebuilding the tree.
    pub reuse_sandbox_directories: bool,
    /// `--experimental_inmemory_sandbox_stashes`: track the contents of stashed sandboxes in memory
    /// so reusing one needs no directory scan (default false, as in Bazel).
    pub inmemory_sandbox_stashes: bool,
    pub process_wrapper_graceful_sigterm: bool,
    /// Optional path to `process-wrapper` binary (`BinTools.getEmbeddedPath("process-wrapper")`).
    pub process_wrapper_path: Option<String>,
    /// Optional path to `linux-sandbox` binary (`LinuxSandboxUtil.getLinuxSandbox`).
    pub linux_sandbox_path: Option<String>,
    /// `--experimental_windows_sandbox_path`: the external `windows-sandbox` binary
    /// (`WindowsSandboxUtil`). When unset, the Windows runner isolates through its sandbox
    /// directory and the Job Object of the in-process wrapper only.
    pub windows_sandbox_path: Option<String>,
    /// Path to the `docker` client (`SandboxModule.getPathToDockerClient`).
    pub docker_client: Option<String>,
    /// `--experimental_docker_image`: image used when the platform names none.
    pub docker_image: String,
    /// `--experimental_docker_privileged`.
    pub docker_privileged: bool,
    /// `--experimental_docker_use_customized_images` (default true).
    pub docker_use_customized_images: bool,
}

impl Default for SandboxOptions {
    fn default() -> Self {
        Self {
            debug: false,
            base: String::new(),
            writable_paths: Vec::new(),
            block_paths: Vec::new(),
            tmpfs_paths: Vec::new(),
            mount_pairs: Vec::new(),
            // `--sandbox_default_allow_network` defaults to true.
            default_allow_network: true,
            force_allow_network: false,
            async_tree_delete_idle_threads: 0,
            limits: BTreeMap::new(),
            enforce_resources_regexp: String::new(),
            use_new_cgroup_implementation: true,
            fake_hostname: false,
            fake_username: false,
            explicit_pseudoterminal: false,
            use_hermetic_linux_sandbox: false,
            reuse_sandbox_directories: false,
            inmemory_sandbox_stashes: false,
            process_wrapper_graceful_sigterm: false,
            process_wrapper_path: None,
            linux_sandbox_path: None,
            windows_sandbox_path: None,
            docker_client: None,
            docker_image: String::new(),
            docker_privileged: false,
            docker_use_customized_images: true,
        }
    }
}

/// `SandboxOptions.MountPairConverter`.
pub fn parse_mount_pair(input: &str) -> Result<(String, String), String> {
    // Split on ':' but not on '\:'.
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = input.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c == ':' && !(i > 0 && chars[i - 1] == '\\') {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    parts.push(cur);
    // Java's split drops trailing empty strings.
    while parts.len() > 1
        && parts
            .last()
            .map(std::string::String::is_empty)
            .unwrap_or(false)
    {
        parts.pop();
    }
    let mut paths = Vec::new();
    for p in parts {
        if p.trim().is_empty() {
            return Err(format!(
                "Input {input} contains one or more empty paths. Input must be a single path to mount inside the sandbox or a mounting pair in the form of 'source:target'"
            ));
        }
        paths.push(p.replace("\\:", ":"));
    }
    if paths.is_empty() || paths.len() > 2 {
        return Err("Input must be a single path to mount inside the sandbox or a mounting pair in the form of 'source:target'".into());
    }
    Ok(if paths.len() == 1 {
        (paths[0].clone(), paths[0].clone())
    } else {
        (paths[0].clone(), paths[1].clone())
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxKind {
    ProcessWrapper,
    Darwin,
    Linux,
    /// `WindowsSandboxedSpawnRunner` (`--experimental_use_windows_sandbox`).
    Windows,
    /// `DockerSandboxedSpawnRunner` (`--experimental_enable_docker_sandbox`).
    Docker,
}

impl std::fmt::Display for SandboxKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl SandboxKind {
    pub fn name(self) -> &'static str {
        match self {
            SandboxKind::ProcessWrapper => "processwrapper-sandbox",
            SandboxKind::Darwin => "darwin-sandbox",
            SandboxKind::Linux => "linux-sandbox",
            SandboxKind::Windows => "windows-sandbox",
            SandboxKind::Docker => "docker",
        }
    }
}

static SELF_DISPATCH_EXE: OnceLock<PathBuf> = OnceLock::new();

#[cfg(unix)]
static DISPATCH_TMP_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(unix)]
extern "C" {
    fn geteuid() -> u32;
    fn getuid() -> u32;
    fn getgid() -> u32;
    fn atexit(cb: extern "C" fn()) -> i32;
}

/// Registers the running `zel` executable as capable of multi-call dispatch for `linux-sandbox`
/// and `process-wrapper` when invoked via a symlink/argv0 with those names.
///
/// Called explicitly from `zel-client`'s `main()` so test harnesses (`cargo test`) never
/// symlink the Rust test runner binary as `linux-sandbox` or `process-wrapper`.
pub fn register_self_dispatch_exe(exe: PathBuf) {
    let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);
    let _ = SELF_DISPATCH_EXE.set(resolved);
}

/// Returns the registered multi-call `zel` binary path, if running inside the `zel` binary.
pub fn self_dispatch_exe() -> Option<&'static Path> {
    SELF_DISPATCH_EXE.get().map(PathBuf::as_path)
}

#[cfg(unix)]
fn materialize_dispatch_symlink(
    link_path: &Path,
    target_exe: &Path,
    preserve_regular_file: bool,
) -> io::Result<()> {
    if let Ok(existing) = std::fs::read_link(link_path) {
        if existing == target_exe {
            return Ok(());
        }
    }
    if preserve_regular_file {
        // Never overwrite a real (non-symlink) standalone binary placed inside a trusted install dir.
        if let Ok(md) = std::fs::symlink_metadata(link_path) {
            if !md.file_type().is_symlink() {
                return Ok(());
            }
        }
    }
    let Some(parent) = link_path.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid dispatch symlink path: {}", link_path.display()),
        ));
    };
    if preserve_regular_file {
        std::fs::create_dir_all(parent)?;
    }
    let name = link_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("tool");
    let tmp = parent.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        DISPATCH_TMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    std::os::unix::fs::symlink(target_exe, &tmp)?;
    if let Err(e) = std::fs::rename(&tmp, link_path) {
        let _ = std::fs::remove_file(&tmp);
        if std::fs::read_link(link_path).ok().as_deref() == Some(target_exe) {
            return Ok(());
        }
        return Err(e);
    }
    if !preserve_regular_file && std::fs::read_link(link_path).ok().as_deref() != Some(target_exe) {
        return Err(io::Error::other(format!(
            "dispatch symlink {} does not point to {}",
            link_path.display(),
            target_exe.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_embedded_sandbox_tools_with(install_base: &Path, target_exe: &Path) -> io::Result<()> {
    materialize_dispatch_symlink(&install_base.join("linux-sandbox"), target_exe, true)?;
    materialize_dispatch_symlink(&install_base.join("process-wrapper"), target_exe, true)?;
    Ok(())
}

#[cfg(unix)]
static REGISTERED_INSTALL_BASE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

#[cfg(unix)]
fn registered_install_base() -> Option<PathBuf> {
    REGISTERED_INSTALL_BASE
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|g| g.clone())
}

/// Ensures `<install_base>/linux-sandbox` and `<install_base>/process-wrapper` symlinks point to
/// the registered multi-call `zel` binary (no-op outside the `zel` binary or on non-Unix).
pub fn ensure_embedded_sandbox_tools(install_base: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        if let Some(exe) = self_dispatch_exe() {
            ensure_embedded_sandbox_tools_with(install_base, exe)?;
            let slot = REGISTERED_INSTALL_BASE.get_or_init(|| Mutex::new(None));
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(install_base.to_path_buf());
            }
        }
    }
    #[cfg(not(unix))]
    let _ = install_base;
    Ok(())
}

#[cfg(unix)]
static SELF_DISPATCH_PRIVATE_DIRS: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();

#[cfg(unix)]
static SELF_DISPATCH_CLEANUP_REGISTERED: OnceLock<()> = OnceLock::new();

#[cfg(unix)]
extern "C" fn cleanup_self_dispatch_private_dirs() {
    if let Some(cache) = SELF_DISPATCH_PRIVATE_DIRS.get() {
        if let Ok(mut map) = cache.try_lock() {
            for (_, dir) in map.drain() {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }
}

#[cfg(unix)]
fn is_private_owned_dir(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(md) = std::fs::symlink_metadata(path) else {
        return false;
    };
    md.is_dir()
        && !md.file_type().is_symlink()
        // SAFETY: `geteuid` has no preconditions.
        && md.uid() == unsafe { geteuid() }
        && (md.mode() & 0o077) == 0
}

#[cfg(unix)]
fn create_private_dispatch_dir(target_exe: &Path) -> io::Result<PathBuf> {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::os::unix::fs::DirBuilderExt;

    let base = std::env::temp_dir();
    // SAFETY: `geteuid` has no preconditions.
    let uid = unsafe { geteuid() };
    let pid = std::process::id();
    for attempt in 0..32u32 {
        let mut h = RandomState::new().build_hasher();
        h.write(target_exe.to_string_lossy().as_bytes());
        h.write_u32(pid);
        h.write_u64(DISPATCH_TMP_ID.fetch_add(1, Ordering::Relaxed));
        h.write_u32(attempt);
        let nonce = h.finish();
        let cand = base.join(format!("zel-sandbox-dispatch-{uid}-{pid}-{nonce:016x}"));
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&cand) {
            Ok(()) => {
                if is_private_owned_dir(&cand) {
                    return Ok(cand);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create private sandbox dispatch directory",
    ))
}

#[cfg(unix)]
fn self_dispatch_cache_dir(target_exe: &Path) -> io::Result<PathBuf> {
    let cache = SELF_DISPATCH_PRIVATE_DIRS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = cache.lock().unwrap();
    if let Some(dir) = map.get(target_exe) {
        if is_private_owned_dir(dir) {
            return Ok(dir.clone());
        }
    }
    let dir = create_private_dispatch_dir(target_exe)?;
    map.insert(target_exe.to_path_buf(), dir.clone());
    // SAFETY: `atexit` is given a plain `extern "C"`-compatible function with no captured state.
    SELF_DISPATCH_CLEANUP_REGISTERED.get_or_init(|| unsafe {
        atexit(cleanup_self_dispatch_private_dirs);
    });
    Ok(dir)
}

fn find_embedded_tool_with(
    exec_root: Option<&Path>,
    tool_name: &str,
    env_var: &str,
    self_exe: Option<&Path>,
    install_base_hint: Option<&Path>,
) -> Option<String> {
    if let Ok(p) = std::env::var(env_var) {
        if !p.is_empty() && Path::new(&p).exists() {
            return Some(p);
        }
    }
    if let Some(er) = exec_root {
        if let Some(output_base) = er.parent().and_then(|p| p.parent()) {
            let install_dir = output_base.join("install");
            let p = install_dir.join(tool_name);
            if p.exists() {
                return Some(p.to_string_lossy().into_owned());
            }
            #[cfg(unix)]
            if let Some(exe) = self_exe {
                // Only create symlinks inside an already-initialized `<output_base>/install` dir
                // so we never create a regular directory that collides with the install symlink.
                if install_dir.is_dir()
                    && materialize_dispatch_symlink(&p, exe, true).is_ok()
                    && p.exists()
                {
                    return Some(p.to_string_lossy().into_owned());
                }
            }
        }
    }
    if let Some(install_base) = install_base_hint {
        let p = install_base.join(tool_name);
        if p.exists() {
            return Some(p.to_string_lossy().into_owned());
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let cand = dir.join(tool_name);
            if cand.exists() {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    #[cfg(unix)]
    if let Some(exe) = self_exe {
        if let Ok(dir) = self_dispatch_cache_dir(exe) {
            let cand = dir.join(tool_name);
            if materialize_dispatch_symlink(&cand, exe, false).is_ok()
                && std::fs::read_link(&cand).ok().as_deref() == Some(exe)
            {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    #[cfg(not(unix))]
    let _ = self_exe;
    None
}

/// `LinuxSandboxedSpawnRunner.isSupported`: live-probes `linux-sandbox` when present on Linux.
pub fn linux_sandbox_supported() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let Some(bin) = find_linux_sandbox_binary_default() else {
        return false;
    };
    crate::linux::probe_linux_sandbox(&bin, None, 15).is_ok()
}

/// Live-probed support check for a specific exec root and `local_sigkill_grace_seconds`.
pub fn linux_sandbox_supported_at(
    exec_root: &Path,
    kill_grace_secs: u64,
    explicit_bin: Option<&str>,
) -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let bin = explicit_bin
        .map(str::to_string)
        .or_else(|| find_linux_sandbox_binary(exec_root));
    let Some(bin) = bin else {
        return false;
    };
    crate::linux::probe_linux_sandbox(&bin, Some(exec_root), kill_grace_secs).is_ok()
}

/// Locates `linux-sandbox` without a specific exec root (env override, initialized install base,
/// sibling binary, or materialized multi-call dispatch symlink for the running `zel` binary).
pub fn find_linux_sandbox_binary_default() -> Option<String> {
    #[cfg(unix)]
    let install_base = registered_install_base();
    #[cfg(not(unix))]
    let install_base: Option<PathBuf> = None;
    find_embedded_tool_with(
        None,
        "linux-sandbox",
        "ZEL_LINUX_SANDBOX",
        self_dispatch_exe(),
        install_base.as_deref(),
    )
}

/// Locates `linux-sandbox` for `exec_root`, preferring `<output_base>/install/linux-sandbox`
/// (materializing a symlink to the running `zel` binary when available).
pub fn find_linux_sandbox_binary(exec_root: &Path) -> Option<String> {
    #[cfg(unix)]
    let install_base = registered_install_base();
    #[cfg(not(unix))]
    let install_base: Option<PathBuf> = None;
    find_embedded_tool_with(
        Some(exec_root),
        "linux-sandbox",
        "ZEL_LINUX_SANDBOX",
        self_dispatch_exe(),
        install_base.as_deref(),
    )
}

/// Locates `process-wrapper` without a specific exec root (env override, initialized install base,
/// sibling binary, or materialized multi-call dispatch symlink for the running `zel` binary).
pub fn find_process_wrapper_binary_default() -> Option<String> {
    #[cfg(unix)]
    let install_base = registered_install_base();
    #[cfg(not(unix))]
    let install_base: Option<PathBuf> = None;
    find_embedded_tool_with(
        None,
        "process-wrapper",
        "ZEL_PROCESS_WRAPPER",
        self_dispatch_exe(),
        install_base.as_deref(),
    )
}

/// Locates `process-wrapper` for `exec_root`, preferring `<output_base>/install/process-wrapper`
/// (materializing a symlink to the running `zel` binary when available).
pub fn find_process_wrapper_binary(exec_root: &Path) -> Option<String> {
    #[cfg(unix)]
    let install_base = registered_install_base();
    #[cfg(not(unix))]
    let install_base: Option<PathBuf> = None;
    find_embedded_tool_with(
        Some(exec_root),
        "process-wrapper",
        "ZEL_PROCESS_WRAPPER",
        self_dispatch_exe(),
        install_base.as_deref(),
    )
}

fn shell_escape_arg(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
                )
        })
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn format_interactive_debug_command(
    argv: &[String],
    env: &BTreeMap<String, String>,
    cwd: &str,
) -> String {
    let mut s = format!("(cd {} && \\\n  exec env - \\\n", shell_escape_arg(cwd));
    for (k, v) in env {
        let _ = writeln!(s, "    {}={} \\", shell_escape_arg(k), shell_escape_arg(v));
    }
    let cmd = argv
        .iter()
        .map(|a| shell_escape_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let _ = write!(s, "  {cmd})");
    s
}

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// `DarwinSandboxedSpawnRunner.isSupported`: runs a trivial command inside `sandbox-exec`.
pub fn darwin_sandbox_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        if !cfg!(target_os = "macos") {
            return false;
        }
        std::process::Command::new(SANDBOX_EXEC)
            .args(["-p", "(version 1) (allow default)", "/usr/bin/true"])
            .current_dir("/usr/bin")
            .env_clear()
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

/// `WindowsSandboxedSpawnRunner.isSupported`: only on Windows, and only when `binary` (the
/// `--experimental_windows_sandbox_path` value) names an existing file.
pub fn windows_sandbox_supported(binary: &Path) -> bool {
    if !cfg!(windows) || !binary.is_file() {
        return false;
    }
    // A corrupt or incompatible helper must not be selected: it has to answer `-h` with exit 0
    // within a few seconds.
    let Ok(mut child) = std::process::Command::new(binary)
        .arg("-h")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Command line for the external `windows-sandbox` binary (`WindowsSandboxUtil.commandLineBuilder`):
/// `<binary> [-W cwd] [-T timeout] [-t kill_delay] [-w writable]... [-b blocked]... -- <argv>`.
#[derive(Debug, Clone, Default)]
pub struct WindowsSandboxCommandLineBuilder {
    pub binary: String,
    pub working_directory: Option<String>,
    pub timeout: Option<Duration>,
    pub kill_delay: Option<Duration>,
    pub writable_paths: Vec<String>,
    /// One `-r` per readable path (`WindowsSandboxUtil`).
    pub readable_paths: Vec<String>,
    pub blocked_paths: Vec<String>,
    /// `-D` when `--sandbox_debug` is set.
    pub debug: bool,
}

impl WindowsSandboxCommandLineBuilder {
    pub fn build(&self, argv: &[String]) -> Vec<String> {
        let mut out = vec![self.binary.clone()];
        if let Some(w) = &self.working_directory {
            out.push("-W".into());
            out.push(w.clone());
        }
        if let Some(t) = self.timeout {
            out.push("-T".into());
            out.push(t.as_secs().to_string());
        }
        if let Some(k) = self.kill_delay {
            out.push("-t".into());
            out.push(k.as_secs().to_string());
        }
        for w in &self.writable_paths {
            out.push("-w".into());
            out.push(w.clone());
        }
        for r in &self.readable_paths {
            out.push("-r".into());
            out.push(r.clone());
        }
        for b in &self.blocked_paths {
            out.push("-b".into());
            out.push(b.clone());
        }
        if self.debug {
            out.push("-D".into());
        }
        out.push("--".into());
        out.extend(argv.iter().cloned());
        out
    }
}

/// `ProcessWrapperSandboxedSpawnRunner.isSupported`: any POSIX system with the wrapper.
pub fn process_wrapper_supported() -> bool {
    cfg!(unix)
}

/// Escapes quotes and backslashes for Apple SBPL Scheme string literals.
pub fn escape_scheme_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// `DarwinSandboxedSpawnRunner.writeConfig`.
pub fn darwin_sandbox_config(
    writable_dirs: &BTreeSet<String>,
    inaccessible_paths: &BTreeSet<String>,
    allow_network: bool,
    statistics_path: Option<&str>,
) -> String {
    let mut o = String::new();
    // Note: In Apple's sandbox configuration language, the *last* matching rule wins.
    o.push_str("(version 1)\n");
    o.push_str("(debug deny)\n");
    o.push_str("(allow default)\n");
    o.push_str("(allow process-exec (with no-sandbox) (literal \"/bin/ps\"))\n");
    if !allow_network {
        o.push_str("(deny network*)\n");
        o.push_str("(allow network-inbound (local ip \"localhost:*\"))\n");
        o.push_str("(allow network* (remote ip \"localhost:*\"))\n");
        o.push_str("(allow network* (remote unix-socket))\n");
    }
    // By default, everything is read-only.
    o.push_str("(deny file-write*)\n");
    o.push_str("(allow file-write*\n");
    for p in writable_dirs {
        let _ = writeln!(o, "    (subpath \"{}\")", escape_scheme_string(p));
    }
    if let Some(s) = statistics_path {
        let _ = writeln!(o, "    (literal \"{}\")", escape_scheme_string(s));
    }
    o.push_str(")\n");
    if !inaccessible_paths.is_empty() {
        o.push_str("(deny file-read*\n");
        for p in inaccessible_paths {
            let _ = writeln!(o, "    (subpath \"{}\")", escape_scheme_string(p));
        }
        o.push_str(")\n");
    }
    o
}

fn resolve(p: &str) -> Option<String> {
    std::fs::canonicalize(p)
        .ok()
        .map(|x| x.to_string_lossy().into_owned())
}

/// Resolves symlinks in `path` as far as possible: if `path` exists, returns its canonical path;
/// otherwise canonicalizes the longest existing ancestor and appends the remaining normal
/// components. macOS Seatbelt (`sandbox-exec`) evaluates `(subpath ...)` / `(literal ...)` rules
/// against canonical paths (e.g. `/private/var/...` rather than `/var/...`).
fn resolve_best_effort(path: &Path) -> String {
    if let Ok(c) = std::fs::canonicalize(path) {
        return c.to_string_lossy().into_owned();
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        match cur.components().next_back() {
            Some(std::path::Component::Normal(name)) => tail.push(name.to_os_string()),
            Some(std::path::Component::CurDir) => {}
            _ => return path.to_string_lossy().into_owned(),
        }
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut c) = std::fs::canonicalize(parent) {
            for comp in tail.into_iter().rev() {
                c.push(comp);
            }
            return c.to_string_lossy().into_owned();
        }
        cur = parent;
    }
    path.to_string_lossy().into_owned()
}

static DEVELOPER_DIR_CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
static SDK_ROOT_CACHE: OnceLock<Mutex<HashMap<(String, String), String>>> = OnceLock::new();

fn trim_ascii_le_space(s: &str) -> &str {
    s.trim_matches(|c: char| (c as u32) <= 0x20)
}

/// Invalid Xcode dotted version (`DottedVersion.fromString`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DottedVersionError {
    #[error("Invalid Xcode version: empty string")]
    Empty,
    #[error("Invalid Xcode version '{version}': empty component")]
    EmptyComponent { version: String },
    #[error("Invalid Xcode version '{version}': component '{component}' must start with digits")]
    MissingDigits { version: String, component: String },
    #[error("Invalid Xcode version '{version}': numeric overflow in '{component}'")]
    NumericOverflow { version: String, component: String },
    #[error("Invalid Xcode version '{version}': invalid suffix in '{component}'")]
    InvalidSuffix { version: String, component: String },
}

/// Validates a dotted version (`DottedVersion.fromString`): one or more `.`-separated components,
/// each starting with a non-negative 32-bit integer followed by optional ASCII `[a-zA-Z0-9]*`.
pub fn validate_dotted_version(version: &str) -> Result<(), DottedVersionError> {
    if version.is_empty() {
        return Err(DottedVersionError::Empty);
    }
    for comp in version.split('.') {
        if comp.is_empty() {
            return Err(DottedVersionError::EmptyComponent {
                version: version.to_string(),
            });
        }
        let digit_len = comp.bytes().take_while(u8::is_ascii_digit).count();
        if digit_len == 0 {
            return Err(DottedVersionError::MissingDigits {
                version: version.to_string(),
                component: comp.to_string(),
            });
        }
        comp[..digit_len]
            .parse::<i32>()
            .map_err(|_| DottedVersionError::NumericOverflow {
                version: version.to_string(),
                component: comp.to_string(),
            })?;
        if !comp[digit_len..].bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(DottedVersionError::InvalidSuffix {
                version: version.to_string(),
                component: comp.to_string(),
            });
        }
    }
    Ok(())
}

fn query_developer_dir(version: &str, client_env: &BTreeMap<String, String>) -> io::Result<String> {
    let cache = DEVELOPER_DIR_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(v) = cache.lock().unwrap().get(version) {
        return Ok(v.clone());
    }
    let mut cmd = std::process::Command::new("/usr/bin/xcode-select");
    cmd.arg("-p").env_clear().envs(client_env);
    let out = cmd
        .output()
        .map_err(|e| io::Error::other(format!("Failed to locate Xcode '{version}': {e}")))?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "xcode-locator failed for Xcode version '{version}': {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let val = trim_ascii_le_space(&String::from_utf8_lossy(&out.stdout)).to_string();
    cache
        .lock()
        .unwrap()
        .insert(version.to_string(), val.clone());
    Ok(val)
}

fn query_sdk_root(developer_dir: &str, apple_sdk_platform: &str) -> io::Result<String> {
    let plat = apple_sdk_platform.to_ascii_lowercase();
    let key = (developer_dir.to_string(), plat.clone());
    let cache = SDK_ROOT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(v) = cache.lock().unwrap().get(&key) {
        return Ok(v.clone());
    }
    let mut cmd = std::process::Command::new("/usr/bin/xcrun");
    cmd.env_clear();
    if !developer_dir.is_empty() {
        cmd.env("DEVELOPER_DIR", developer_dir);
    }
    let out = cmd
        .args(["--sdk", &plat, "--show-sdk-path"])
        .output()
        .map_err(|e| io::Error::other(format!("xcrun failed for SDK '{plat}': {e}")))?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "xcrun failed for SDK '{plat}' (status {}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let val = trim_ascii_le_space(&String::from_utf8_lossy(&out.stdout)).to_string();
    cache.lock().unwrap().insert(key, val.clone());
    Ok(val)
}

/// Testable core of `XcodeLocalEnvProvider.rewriteLocalEnv`.
pub fn rewrite_xcode_local_env_with<FLoc, FSdk>(
    env: &BTreeMap<String, String>,
    client_env: &BTreeMap<String, String>,
    mut locate_xcode: FLoc,
    mut query_sdk: FSdk,
) -> io::Result<BTreeMap<String, String>>
where
    FLoc: FnMut(&str, &BTreeMap<String, String>) -> io::Result<String>,
    FSdk: FnMut(&str, &str) -> io::Result<String>,
{
    let mut r = rewrite_local_env(env, client_env);
    let contains_xcode_version = r.contains_key("XCODE_VERSION_OVERRIDE");
    let contains_apple_sdk_platform = r.contains_key("APPLE_SDK_PLATFORM");
    if !contains_xcode_version && !contains_apple_sdk_platform {
        return Ok(r);
    }
    let mut developer_dir = String::new();
    if contains_xcode_version && !r.contains_key("DEVELOPER_DIR") {
        let version = r["XCODE_VERSION_OVERRIDE"].clone();
        if version.starts_with('/') {
            developer_dir = version;
        } else {
            validate_dotted_version(&version)
                .map_err(|m| io::Error::new(io::ErrorKind::InvalidInput, m.to_string()))?;
            developer_dir = locate_xcode(&version, client_env)?;
        }
        r.insert("DEVELOPER_DIR".to_string(), developer_dir.clone());
    }
    if contains_apple_sdk_platform {
        if r.contains_key("SDKROOT") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cannot resolve APPLE_SDK_PLATFORM when SDKROOT is already set",
            ));
        }
        let sdk_platform = r["APPLE_SDK_PLATFORM"].clone();
        let sdk_root = query_sdk(&developer_dir, &sdk_platform)?;
        r.insert("SDKROOT".to_string(), sdk_root);
    }
    Ok(r)
}

/// `PosixLocalEnvProvider.rewriteLocalEnv`: TMPDIR from the client environment (if absolute) or `/tmp`.
pub fn rewrite_local_env(
    env: &BTreeMap<String, String>,
    client_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut r: BTreeMap<String, String> = env
        .iter()
        .filter(|(k, _)| *k != "TMPDIR")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let p = client_env
        .get("TMPDIR")
        .filter(|s| !s.is_empty() && Path::new(s.as_str()).is_absolute())
        .cloned()
        .unwrap_or_else(|| "/tmp".to_string());
    r.insert("TMPDIR".to_string(), p);
    r
}

fn lookup_env_ci<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<(&'a str, &'a str)> {
    if let Some((k, v)) = env.get_key_value(key) {
        return Some((k.as_str(), v.as_str()));
    }
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(k, v)| (k.as_str(), v.as_str()))
}

fn contains_env_ci(env: &BTreeMap<String, String>, key: &str) -> bool {
    env.contains_key(key) || env.keys().any(|k| k.eq_ignore_ascii_case(key))
}

fn insert_env_ci(env: &mut BTreeMap<String, String>, key: &str, value: String) {
    let dup_keys: Vec<String> = env
        .keys()
        .filter(|k| k.eq_ignore_ascii_case(key) && k.as_str() != key)
        .cloned()
        .collect();
    for dk in dup_keys {
        env.remove(&dk);
    }
    env.insert(key.to_string(), value);
}

/// `WindowsLocalEnvProvider.rewriteLocalEnv`:
/// - Rewrites `TMP` and `TEMP` (with `\` separators) from `client_env["TMP"]`, falling back to
///   `client_env["TEMP"]`, then `fallback_tmp_dir` (case-insensitive lookup).
/// - Deduplicates case-insensitive Windows environment keys (e.g. `Path` vs `PATH`, preferring
///   canonical `PATH`).
/// - Preserves `SystemRoot`, `COMSPEC`, and `PATHEXT` from `client_env` when not already present
///   in `env`.
pub fn rewrite_windows_local_env(
    env: &BTreeMap<String, String>,
    client_env: &BTreeMap<String, String>,
    fallback_tmp_dir: &str,
) -> BTreeMap<String, String> {
    let mut r = BTreeMap::new();
    // Copy non-TMP/TEMP entries while deduplicating case variants (canonical `PATH` wins over `Path`).
    for (k, v) in env {
        if k.eq_ignore_ascii_case("TMP") || k.eq_ignore_ascii_case("TEMP") {
            continue;
        }
        if k.eq_ignore_ascii_case("PATH") {
            if k == "PATH" || !contains_env_ci(&r, "PATH") {
                insert_env_ci(&mut r, "PATH", v.clone());
            }
        } else if let Some(existing_key) = r.keys().find(|ek| ek.eq_ignore_ascii_case(k)).cloned() {
            if k.as_str() == existing_key.as_str() {
                r.insert(k.clone(), v.clone());
            }
        } else {
            r.insert(k.clone(), v.clone());
        }
    }

    let tmp_raw = lookup_env_ci(client_env, "TMP")
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())
        .or_else(|| {
            lookup_env_ci(client_env, "TEMP")
                .map(|(_, v)| v)
                .filter(|v| !v.is_empty())
        })
        .unwrap_or(fallback_tmp_dir);
    let tmp_win = tmp_raw.replace('/', "\\");
    insert_env_ci(&mut r, "TMP", tmp_win.clone());
    insert_env_ci(&mut r, "TEMP", tmp_win);

    for sys_var in ["SystemRoot", "COMSPEC", "PATHEXT"] {
        if !contains_env_ci(&r, sys_var) {
            if let Some((_, val)) = lookup_env_ci(client_env, sys_var) {
                if !val.is_empty() {
                    r.insert(sys_var.to_string(), val.to_string());
                }
            }
        }
    }

    r
}

/// `LocalEnvProvider.forCurrentOs(clientEnv).rewriteLocalEnv(...)`:
/// On Darwin, applies `XcodeLocalEnvProvider` (`TMPDIR` + `DEVELOPER_DIR`/`SDKROOT` when
/// `XCODE_VERSION_OVERRIDE` or `APPLE_SDK_PLATFORM` is present, keeping those override keys).
/// On Windows, applies `WindowsLocalEnvProvider`.
/// On other Unix platforms, applies `PosixLocalEnvProvider`.
pub fn rewrite_local_env_for_current_os(
    env: &BTreeMap<String, String>,
    client_env: &BTreeMap<String, String>,
    _execution_info: &BTreeMap<String, String>,
) -> io::Result<BTreeMap<String, String>> {
    if cfg!(target_os = "macos") {
        rewrite_xcode_local_env_with(env, client_env, query_developer_dir, query_sdk_root)
    } else if cfg!(windows) {
        let fallback = std::env::temp_dir().to_string_lossy().into_owned();
        Ok(rewrite_windows_local_env(env, client_env, &fallback))
    } else {
        Ok(rewrite_local_env(env, client_env))
    }
}

// ---------------------------------------------------------------------------------------------
// SandboxHelpers
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct SandboxInputs {
    /// `None` means an empty file (`EmptyActionInput`).
    pub files: BTreeMap<PathFragment, Option<PathBuf>>,
    pub virtual_inputs: BTreeMap<PathFragment, Vec<u8>>,
    pub symlinks: BTreeMap<PathFragment, PathFragment>,
}

impl SandboxInputs {
    pub fn limited_copy(&self, allowed: &BTreeSet<PathFragment>) -> Self {
        Self {
            files: self
                .files
                .iter()
                .filter(|(k, _)| allowed.contains(*k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            virtual_inputs: BTreeMap::new(),
            symlinks: self
                .symlinks
                .iter()
                .filter(|(k, _)| allowed.contains(*k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxOutputs {
    /// exec_path -> sandbox_path
    pub files: BTreeMap<PathFragment, PathFragment>,
    /// exec_path -> sandbox_path
    pub dirs: BTreeMap<PathFragment, PathFragment>,
}

/// In-memory representation of a worker/sandbox root (`SandboxHelpers.SandboxContents`).
#[derive(Debug, Clone, Default)]
pub struct SandboxContents {
    /// `None` = empty file, `Some(target)` = symlink target.
    pub file_map: BTreeMap<String, Option<PathFragment>>,
    pub dir_map: BTreeMap<String, SandboxContents>,
}

impl SandboxContents {
    /// Records the file or symlink `path` (`None` = empty file, `Some(target)` = symlink).
    fn insert_file(&mut self, path: &PathFragment, val: Option<PathFragment>) {
        let mut cur = self;
        if let Some(parent) = path.parent_directory() {
            for seg in parent.segments() {
                cur = cur.dir_map.entry(seg.to_string()).or_default();
            }
        }
        cur.file_map.insert(path.base_name().to_string(), val);
    }

    /// Records the directory `path`.
    fn insert_dir(&mut self, path: &PathFragment) {
        let mut cur = self;
        for seg in path.segments() {
            cur = cur.dir_map.entry(seg.to_string()).or_default();
        }
    }
}

/// What the runner knows about the tree of a sandbox without listing it
/// (`--experimental_inmemory_sandbox_stashes`): `contents` is what the tree held once its setup
/// finished, `stamp` (time since the epoch) is when that was, so a directory whose change time
/// is not newer than `stamp` still holds exactly that.
#[derive(Debug, Clone)]
pub struct StashRecord {
    contents: SandboxContents,
    stamp: Duration,
}

/// The change time of `md` as a time since the epoch (`None` where the platform has none).
fn change_time(md: &std::fs::Metadata) -> Option<Duration> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let secs = u64::try_from(md.ctime()).ok()?;
        Some(Duration::new(secs, u32::try_from(md.ctime_nsec()).ok()?))
    }
    #[cfg(not(unix))]
    {
        let _ = md;
        None
    }
}

/// Slack for directory change times: the kernel stamps changes with a clock that can lag the
/// real time by a few milliseconds, so a change right after a stamp could look older than it.
const STASH_DIR_STAMP_SLACK: Duration = Duration::from_millis(50);

pub struct SandboxHelpers;

impl SandboxHelpers {
    /// `SandboxHelpers.getTmpDirPath`: `<work_dir>/../../<basename(work_dir.parent)>-tmp`.
    pub fn get_tmp_dir_path(work_dir: &Path) -> PathBuf {
        let parent = work_dir.parent().unwrap_or(work_dir);
        let grandparent = parent.parent().unwrap_or(parent);
        let base = parent
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("worker");
        grandparent.join(format!("{base}-tmp"))
    }

    /// `SandboxHelpers.getOutputs`: separates regular file outputs and directory outputs,
    /// applying `spawn.path_mapper` to compute the sandbox-side path.
    pub fn get_outputs(spawn: &Spawn) -> SandboxOutputs {
        let mut files = BTreeMap::new();
        let mut dirs = BTreeMap::new();
        let is_dir_out = |p: &ExecPath| -> bool {
            spawn.output_dirs.contains(p)
                || (spawn.mnemonic == "TestRunner"
                    && (p.path_string().ends_with("/test.outputs")
                        || p.path_string().ends_with("/_coverage")))
        };
        for out in &spawn.outputs {
            let mapped = spawn.path_mapper.map(out);
            if is_dir_out(out) {
                dirs.insert(out.clone().into_fragment(), mapped);
            } else {
                files.insert(out.clone().into_fragment(), mapped);
            }
        }
        for dir in &spawn.output_dirs {
            let mapped = spawn.path_mapper.map(dir);
            dirs.entry(dir.clone().into_fragment()).or_insert(mapped);
        }
        SandboxOutputs { files, dirs }
    }

    /// `SandboxHelpers.processInputFiles`: requires `HIERARCHICAL_COMPARATOR` map, drops entries
    /// nested under non-symlinks, keeps entries nested under symlinks, writes virtual inputs
    /// atomically to `exec_root`, stores `Empty` as `None`, and reads symlink targets.
    pub fn process_input_files(
        input_map: &BTreeMap<HierarchicalPath, ExpandedInput>,
        exec_root: &Path,
        cancel: Option<&CancelFlag>,
    ) -> io::Result<(SandboxInputs, BTreeSet<PathFragment>)> {
        let mut files = BTreeMap::new();
        let mut symlinks = BTreeMap::new();
        let mut virtual_inputs = BTreeMap::new();
        let mut empty_dirs = BTreeSet::new();
        let mut last_file: Option<PathFragment> = None;

        for (HierarchicalPath(path), entry) in input_map {
            if crate::process_wrapper::is_cancelled(cancel) {
                return Err(cancelled_error());
            }
            if let Some(prev) = &last_file {
                if path.starts_with(prev) {
                    continue;
                }
            }
            match entry {
                ExpandedInput::EmptyDirectory(_orig) => {
                    last_file = Some(path.clone());
                    empty_dirs.insert(path.clone());
                }
                ExpandedInput::Virtual(v) => {
                    let digest = v.atomically_write_relative_to(exec_root)?;
                    virtual_inputs.insert(v.exec_path().clone(), digest);
                    last_file = Some(path.clone());
                    files.insert(
                        path.clone(),
                        Some(exec_root.join(v.exec_path().path_string())),
                    );
                }
                ExpandedInput::Empty => {
                    last_file = Some(path.clone());
                    files.insert(path.clone(), None);
                }
                ExpandedInput::File {
                    exec_path,
                    is_symlink,
                } => {
                    let src = exec_root.join(exec_path.path_string());
                    if *is_symlink {
                        last_file = None;
                        let target = std::fs::read_link(&src)?;
                        symlinks.insert(
                            path.clone(),
                            PathFragment::create(&target.to_string_lossy()),
                        );
                    } else {
                        // A non-symlink ActionInput that happens to point to a symlink on disk
                        // is a plain file input as well (`SandboxHelpers.java:707` goes by
                        // `actionInput.isSymlink()` only), so there is no need to look at the
                        // path: that was one lstat per input per action.
                        last_file = Some(path.clone());
                        files.insert(path.clone(), Some(src));
                    }
                }
            }
        }
        Ok((
            SandboxInputs {
                files,
                virtual_inputs,
                symlinks,
            },
            empty_dirs,
        ))
    }

    /// `SandboxHelpers.populateInputsAndDirsToCreate`.
    pub fn populate_inputs_and_dirs_to_create<'a>(
        writable_sandbox_dirs: &BTreeSet<PathFragment>,
        inputs_to_create: &mut BTreeSet<PathFragment>,
        dirs_to_create: &mut BTreeSet<PathFragment>,
        input_files: impl Iterator<Item = &'a PathFragment>,
        outputs: &SandboxOutputs,
    ) {
        for inp in input_files {
            inputs_to_create.insert(inp.clone());
            if let Some(parent) = inp.parent_directory() {
                if !parent.is_empty() {
                    dirs_to_create.insert(parent);
                }
            }
        }
        for file in outputs.files.values() {
            if let Some(parent) = file.parent_directory() {
                if !parent.is_empty() {
                    dirs_to_create.insert(parent);
                }
            }
        }
        for dir in outputs.dirs.values() {
            if !dir.is_empty() {
                dirs_to_create.insert(dir.clone());
            }
        }
        for w in writable_sandbox_dirs {
            if !w.is_empty() {
                dirs_to_create.insert(w.clone());
            }
        }
    }

    /// `SandboxHelpers.createDirectories`.
    pub fn create_directories(
        dirs_to_create: &BTreeSet<PathFragment>,
        dir: &Path,
        strict: bool,
        cancel: Option<&CancelFlag>,
    ) -> io::Result<()> {
        let norm = |p: &Path| PathFragment::create(&p.to_string_lossy());
        let mut known: BTreeSet<PathFragment> = BTreeSet::new();
        known.insert(norm(dir));
        if let Some(p) = dir.parent() {
            known.insert(norm(p));
        }
        known.insert(norm(&Self::get_tmp_dir_path(dir)));

        fn create_dir_in_root(
            path: &Path,
            known: &mut BTreeSet<PathFragment>,
            sandbox_exec_root: &Path,
        ) -> io::Result<()> {
            let key = PathFragment::create(&path.to_string_lossy());
            if known.contains(&key) {
                return Ok(());
            }
            let parent = path.parent().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Path {} is not under/siblings of sandboxExecRoot: {}",
                        path.display(),
                        sandbox_exec_root.display()
                    ),
                )
            })?;
            create_dir_in_root(parent, known, sandbox_exec_root)?;
            match std::fs::create_dir(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            known.insert(key);
            Ok(())
        }

        for path in dirs_to_create {
            if crate::process_wrapper::is_cancelled(cancel) {
                return Err(cancelled_error());
            }
            if path.is_empty() {
                continue;
            }
            if strict {
                if path.is_absolute() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("absolute path not allowed in strict sandbox: {path}"),
                    ));
                }
                if path.contains_uplevel_references() && path.is_multi_segment() {
                    if let Some(seg1) = path.get_segment(1) {
                        if seg1 == ".." || seg1.contains("..") {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("{path} escapes the sandbox exec root."),
                            ));
                        }
                    }
                }
            }
            // Join segment by segment (using normalized PathFragment) so `..` stays relative to `dir`.
            let target = if path.is_absolute() {
                PathBuf::from(path.path_string())
            } else {
                let mut cur = dir.to_path_buf();
                for seg in path.segments() {
                    if seg == ".." {
                        cur = cur.parent().unwrap_or(&cur).to_path_buf();
                    } else if seg != "." && !seg.is_empty() {
                        cur.push(seg);
                    }
                }
                cur
            };
            create_dir_in_root(&target, &mut known, dir)?;
        }
        Ok(())
    }

    fn path_relative_to_work_dir(
        abs_path: &Path,
        work_dir: &Path,
        execroot: &Path,
    ) -> PathFragment {
        if let Ok(rel) = abs_path.strip_prefix(work_dir) {
            PathFragment::create(&rel.to_string_lossy())
        } else if let Ok(rel) = abs_path.strip_prefix(execroot) {
            PathFragment::create("../").get_relative(&PathFragment::create(&rel.to_string_lossy()))
        } else {
            PathFragment::create(&abs_path.to_string_lossy())
        }
    }

    fn expected_target(path: &PathFragment, inputs: &SandboxInputs) -> Option<PathFragment> {
        if let Some(Some(file)) = inputs.files.get(path) {
            return Some(PathFragment::create(&file.to_string_lossy()));
        }
        inputs.symlinks.get(path).cloned()
    }

    /// `SandboxHelpers.cleanExisting`: cleans `root` (`work_dir.parent()`) to match `inputs` &
    /// `dirs_to_create`, removing already-valid entries from `inputs_to_create` & `dirs_to_create`.
    pub fn clean_existing(
        root: &Path,
        inputs: &SandboxInputs,
        inputs_to_create: &mut BTreeSet<PathFragment>,
        dirs_to_create: &mut BTreeSet<PathFragment>,
        work_dir: &Path,
        sandbox_contents: Option<&SandboxContents>,
        cancel: Option<&CancelFlag>,
    ) -> io::Result<()> {
        let inaccessible_helper_dir = work_dir.join("inaccessibleHelperDir");
        if inaccessible_helper_dir.exists() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(
                    &inaccessible_helper_dir,
                    std::fs::Permissions::from_mode(0o700),
                );
            }
        }
        let mut prefix_dirs: BTreeSet<PathFragment> = BTreeSet::new();
        for dir in dirs_to_create.iter() {
            if crate::process_wrapper::is_cancelled(cancel) {
                return Err(cancelled_error());
            }
            let mut parent = dir.parent_directory();
            while let Some(p) = parent {
                if p.is_empty() || !prefix_dirs.insert(p.clone()) {
                    break;
                }
                parent = p.parent_directory();
            }
        }
        if let Some(contents) = sandbox_contents {
            Self::clean_recursively_in_memory(
                root,
                inputs,
                inputs_to_create,
                dirs_to_create,
                work_dir,
                &prefix_dirs,
                contents,
                cancel,
            )
        } else {
            Self::clean_recursively(
                root,
                inputs,
                inputs_to_create,
                dirs_to_create,
                work_dir,
                &prefix_dirs,
                cancel,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn clean_recursively_in_memory(
        root: &Path,
        inputs: &SandboxInputs,
        inputs_to_create: &mut BTreeSet<PathFragment>,
        dirs_to_create: &mut BTreeSet<PathFragment>,
        work_dir: &Path,
        prefix_dirs: &BTreeSet<PathFragment>,
        stash: &SandboxContents,
        cancel: Option<&CancelFlag>,
    ) -> io::Result<()> {
        let execroot = work_dir.parent().unwrap_or(work_dir);
        for (name, target) in &stash.file_map {
            if crate::process_wrapper::is_cancelled(cancel) {
                return Err(cancelled_error());
            }
            let abs_path = root.join(name);
            let rel = Self::path_relative_to_work_dir(&abs_path, work_dir, execroot);
            let expected = Self::expected_target(&rel, inputs);
            let should_keep = match target {
                None => matches!(inputs.files.get(&rel), Some(None)),
                Some(t) => expected.as_ref() == Some(t),
            };
            if should_keep {
                inputs_to_create.remove(&rel);
            } else {
                delete_tree(&abs_path)?;
            }
        }
        for (name, sub) in &stash.dir_map {
            if crate::process_wrapper::is_cancelled(cancel) {
                return Err(cancelled_error());
            }
            let abs_path = root.join(name);
            let rel = Self::path_relative_to_work_dir(&abs_path, work_dir, execroot);
            if abs_path == work_dir {
                Self::clean_recursively_in_memory(
                    &abs_path,
                    inputs,
                    inputs_to_create,
                    dirs_to_create,
                    work_dir,
                    prefix_dirs,
                    sub,
                    cancel,
                )?;
            } else if dirs_to_create.contains(&rel) || prefix_dirs.contains(&rel) {
                Self::clean_recursively_in_memory(
                    &abs_path,
                    inputs,
                    inputs_to_create,
                    dirs_to_create,
                    work_dir,
                    prefix_dirs,
                    sub,
                    cancel,
                )?;
                dirs_to_create.remove(&rel);
            } else {
                delete_tree(&abs_path)?;
            }
        }
        Ok(())
    }

    fn clean_recursively(
        root: &Path,
        inputs: &SandboxInputs,
        inputs_to_create: &mut BTreeSet<PathFragment>,
        dirs_to_create: &mut BTreeSet<PathFragment>,
        work_dir: &Path,
        prefix_dirs: &BTreeSet<PathFragment>,
        cancel: Option<&CancelFlag>,
    ) -> io::Result<()> {
        let execroot = work_dir.parent().unwrap_or(work_dir);
        let rd = match std::fs::read_dir(root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        for entry in rd {
            if crate::process_wrapper::is_cancelled(cancel) {
                return Err(cancelled_error());
            }
            let entry = entry?;
            let abs_path = entry.path();
            let ft = entry.file_type()?;
            if abs_path == work_dir {
                if ft.is_dir() && !ft.is_symlink() {
                    Self::clean_recursively(
                        &abs_path,
                        inputs,
                        inputs_to_create,
                        dirs_to_create,
                        work_dir,
                        prefix_dirs,
                        cancel,
                    )?;
                } else {
                    delete_tree(&abs_path)?;
                    std::fs::create_dir_all(work_dir)?;
                }
                continue;
            }
            let rel = Self::path_relative_to_work_dir(&abs_path, work_dir, execroot);
            let expected = Self::expected_target(&rel, inputs);
            if let Some(exp) = expected {
                if ft.is_symlink() {
                    if let Ok(actual) = std::fs::read_link(&abs_path) {
                        if PathFragment::create(&actual.to_string_lossy()) == exp {
                            inputs_to_create.remove(&rel);
                            continue;
                        }
                    }
                }
                delete_tree(&abs_path)?;
            } else if ft.is_dir() && !ft.is_symlink() {
                if dirs_to_create.contains(&rel) || prefix_dirs.contains(&rel) {
                    Self::clean_recursively(
                        &abs_path,
                        inputs,
                        inputs_to_create,
                        dirs_to_create,
                        work_dir,
                        prefix_dirs,
                        cancel,
                    )?;
                    dirs_to_create.remove(&rel);
                } else {
                    delete_tree(&abs_path)?;
                }
            } else if matches!(inputs.files.get(&rel), Some(None)) && ft.is_file() {
                inputs_to_create.remove(&rel);
            } else if !inputs_to_create.contains(&rel) {
                delete_tree(&abs_path)?;
            }
        }
        Ok(())
    }

    /// `SandboxHelpers.updateContentMap`: brings `contents` (what the tree under `root` held at
    /// `stamp`) up to date after the action ran, deleting from disk whatever the action added and
    /// the setup did not create. Only directories whose change time is newer than `stamp` are
    /// listed; the others still hold what `contents` says.
    pub fn update_content_map(
        root: &Path,
        stamp: Duration,
        contents: &mut SandboxContents,
    ) -> io::Result<()> {
        let md = std::fs::symlink_metadata(root)?;
        let dir_stamp = stamp.saturating_sub(STASH_DIR_STAMP_SLACK);
        // Without a change time (non-Unix) every directory is listed.
        if change_time(&md).is_none_or(|c| c > dir_stamp) {
            let mut dirs_to_keep = std::collections::HashSet::new();
            let mut files_to_keep = std::collections::HashSet::new();
            for entry in std::fs::read_dir(root)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = entry.path();
                let ft = entry.file_type()?;
                let untouched = |expect_link: bool| -> io::Result<bool> {
                    let known = match contents.file_map.get(&name) {
                        Some(Some(_)) => expect_link,
                        Some(None) => !expect_link,
                        None => false,
                    };
                    if !known {
                        return Ok(false);
                    }
                    let md = std::fs::symlink_metadata(&path)?;
                    Ok(change_time(&md).is_some_and(|c| c <= dir_stamp))
                };
                if ft.is_symlink() {
                    if untouched(true)? {
                        files_to_keep.insert(name);
                    } else {
                        delete_tree(&path)?;
                    }
                } else if ft.is_dir() {
                    if let Some(sub) = contents.dir_map.get_mut(&name) {
                        dirs_to_keep.insert(name);
                        Self::update_content_map(&path, stamp, sub)?;
                    } else {
                        delete_tree(&path)?;
                    }
                } else if ft.is_file() {
                    if untouched(false)? {
                        files_to_keep.insert(name);
                    } else {
                        delete_tree(&path)?;
                    }
                } else {
                    delete_tree(&path)?;
                }
            }
            contents.dir_map.retain(|k, _| dirs_to_keep.contains(k));
            contents.file_map.retain(|k, _| files_to_keep.contains(k));
        } else {
            for (name, sub) in &mut contents.dir_map {
                Self::update_content_map(&root.join(name), stamp, sub)?;
            }
        }
        Ok(())
    }

    pub fn create_content_map(
        work_dir: &Path,
        inputs: &SandboxInputs,
        outputs: &SandboxOutputs,
    ) -> SandboxContents {
        let mut ws = SandboxContents::default();
        for (k, v) in &inputs.files {
            if !k.contains_uplevel_references() {
                ws.insert_file(
                    k,
                    v.as_ref()
                        .map(|p| PathFragment::create(&p.to_string_lossy())),
                );
            }
        }
        for (k, v) in &inputs.symlinks {
            if !k.contains_uplevel_references() {
                ws.insert_file(k, Some(v.clone()));
            }
        }
        for f in outputs.files.values() {
            if let Some(p) = f.parent_directory() {
                if !p.is_empty() && !p.contains_uplevel_references() {
                    ws.insert_dir(&p);
                }
            }
        }
        for d in outputs.dirs.values() {
            if !d.is_empty() && !d.contains_uplevel_references() {
                ws.insert_dir(d);
            }
        }
        let mut root = SandboxContents::default();
        let base = work_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("_main")
            .to_string();
        root.dir_map.insert(base, ws);
        root
    }

    /// `SandboxHelpers.moveOutputs`: moves `files` then `dirs` from `source_root/<sandbox_path>`
    /// to `target_root/<exec_path>`, deleting existing targets (`delete_tree`, aborting on error),
    /// and falling back to copy with `0644`/`0755` retry on unreadable files/directories.
    pub fn move_outputs(
        outputs: &SandboxOutputs,
        source_root: &Path,
        target_root: &Path,
    ) -> io::Result<()> {
        for (exec_path, sandbox_path) in outputs.files.iter().chain(outputs.dirs.iter()) {
            let source = source_root.join(sandbox_path.path_string());
            let target = target_root.join(exec_path.path_string());
            let md = match std::fs::symlink_metadata(&source) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            io_context(delete_tree(&target), "deleting stale output", &target)?;
            if let Some(p) = target.parent() {
                io_context(std::fs::create_dir_all(p), "creating output directory", p)?;
            }
            if std::fs::rename(&source, &target).is_err() {
                if md.file_type().is_symlink() {
                    #[cfg(unix)]
                    {
                        let t = std::fs::read_link(&source)?;
                        std::os::unix::fs::symlink(t, &target)?;
                    }
                    #[cfg(not(unix))]
                    std::fs::copy(&source, &target)?;
                } else if md.is_file() {
                    io_context(
                        copy_file_with_chmod_retry(&source, &target),
                        "moving sandbox output (copy fallback) from",
                        &source,
                    )?;
                } else if md.is_dir() {
                    io_context(
                        copy_dir_with_chmod_retry(&source, &target),
                        "moving sandbox output directory (copy fallback) from",
                        &source,
                    )?;
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "Don't know how to copy {} into {} because it has an unsupported type",
                            source.display(),
                            target.display()
                        ),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Adds the failing operation and path to an I/O error, keeping its kind. Bare OS errors such as
/// "No such file or directory (os error 2)" otherwise give no hint which sandbox step failed.
fn io_context<T>(r: io::Result<T>, op: &str, path: &Path) -> io::Result<T> {
    r.map_err(|e| io::Error::new(e.kind(), format!("{op} {}: {e}", path.display())))
}

fn copy_file_with_chmod_retry(source: &Path, target: &Path) -> io::Result<()> {
    match std::fs::copy(source, target) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(source, std::fs::Permissions::from_mode(0o644));
            }
            std::fs::copy(source, target)?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn copy_dir_with_chmod_retry(source: &Path, target: &Path) -> io::Result<()> {
    let rd = match std::fs::read_dir(source) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(source, std::fs::Permissions::from_mode(0o755));
            }
            std::fs::read_dir(source)?
        }
        Err(e) => return Err(e),
    };
    std::fs::create_dir(target)?;
    for e in rd {
        let e = e?;
        let src_child = e.path();
        let dst_child = target.join(e.file_name());
        let md = std::fs::symlink_metadata(&src_child)?;
        if md.file_type().is_symlink() {
            #[cfg(unix)]
            {
                let t = std::fs::read_link(&src_child)?;
                std::os::unix::fs::symlink(t, &dst_child)?;
            }
            #[cfg(not(unix))]
            std::fs::copy(&src_child, &dst_child)?;
        } else if md.is_dir() {
            copy_dir_with_chmod_retry(&src_child, &dst_child)?;
        } else if md.is_file() {
            copy_file_with_chmod_retry(&src_child, &dst_child)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Don't know how to copy {} to {}",
                    src_child.display(),
                    dst_child.display()
                ),
            ));
        }
    }
    Ok(())
}

/// `Spawns.requiresNetwork(spawn, defaultSandboxAllowNetwork)`.
pub fn requires_network(spawn: &Spawn, default_allow: bool) -> bool {
    if spawn.execution_info.contains_key("block-network") {
        return false;
    }
    if spawn.execution_info.contains_key("requires-network") {
        return true;
    }
    default_allow
}

/// `Spawns.mayBeSandboxed`.
pub fn may_be_sandboxed(spawn: &Spawn) -> bool {
    !(spawn.execution_info.contains_key("nosandbox")
        || spawn.execution_info.contains_key("no-sandbox")
        || spawn.execution_info.contains_key("local"))
}

/// Snapshot of a real regular-file input before a hermetic hardlinked sandbox run.
#[derive(Debug, Clone)]
pub struct HermeticInputSnapshot {
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<std::time::SystemTime>,
}

/// Verifies that no real regular-file input captured in `snapshots` was mutated via its hardlink
/// during hermetic sandbox execution.
pub fn verify_hermetic_inputs_unchanged(snapshots: &[HermeticInputSnapshot]) -> io::Result<()> {
    for snap in snapshots {
        if let Ok(md) = std::fs::metadata(&snap.path) {
            if md.is_file() && (md.len() != snap.size || md.modified().ok() != snap.modified) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Input file '{}' was modified during hermetic sandbox execution.",
                        snap.path.display()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Result of preparing a sandbox, kept for diagnostics (`--sandbox_debug`).
#[derive(Debug, Clone)]
pub struct SandboxLayout {
    pub sandbox_path: PathBuf,
    pub sandbox_exec_root: PathBuf,
    pub writable_dirs: BTreeSet<String>,
    pub outputs: SandboxOutputs,
    pub hermetic_file_snapshots: Vec<HermeticInputSnapshot>,
    /// With `--experimental_inmemory_sandbox_stashes`: what the sandbox tree held when its setup
    /// finished, handed to the stash when the spawn is done.
    pub stash_record: Arc<Mutex<Option<StashRecord>>>,
}

static INITIALIZED_SANDBOX_BASES: OnceLock<Mutex<std::collections::HashSet<PathBuf>>> =
    OnceLock::new();
static STALE_TRASH_IDS: AtomicU64 = AtomicU64::new(1);

/// `SandboxModule.beforeCommand`: on the first build for a given `sandbox_base`, wipes any
/// leftover stale sandbox directories (`stale-trash-N` rename + helper chmod + `delete_tree`),
/// propagating setup I/O errors so callers report `Sandbox.INITIALIZATION_FAILURE` (exit 36).
pub fn initialize_sandbox_base(sandbox_base: &Path) -> io::Result<()> {
    initialize_sandbox_base_with(sandbox_base, None)
}

/// [`initialize_sandbox_base`] with an optional `AsynchronousTreeDeleter`: leftovers are moved to
/// the trash directory and deleted in the background; if that fails (e.g. renames across overlay
/// layers) the whole base is deleted synchronously.
pub fn initialize_sandbox_base_with(
    sandbox_base: &Path,
    deleter: Option<&crate::tree_deleter::AsyncTreeDeleter>,
) -> io::Result<()> {
    let seen =
        INITIALIZED_SANDBOX_BASES.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    let first_time = seen.lock().unwrap().insert(sandbox_base.to_path_buf());
    if let (true, true, Some(d)) = (first_time, sandbox_base.exists(), deleter) {
        chmod_inaccessible_helpers_writable(sandbox_base);
        let trash = sandbox_base.join(crate::tree_deleter::MOVED_TRASH_DIR);
        let wipe = || -> io::Result<()> {
            if trash.exists() {
                // Stale trash from a previous server instance.
                let stale = sandbox_base.join(format!(
                    "stale-trash-{}",
                    STALE_TRASH_IDS.fetch_add(1, Ordering::SeqCst)
                ));
                std::fs::rename(&trash, &stale)?;
                std::fs::create_dir(&trash)?;
                d.delete_tree(&stale)?;
            } else {
                std::fs::create_dir(&trash)?;
            }
            for entry in std::fs::read_dir(sandbox_base)? {
                let entry = entry?;
                let path = entry.path();
                let name = entry.file_name();
                if name == crate::tree_deleter::MOVED_TRASH_DIR {
                    continue;
                }
                if name == "inaccessibleHelperDir" {
                    delete_tree(&path)?;
                } else if std::fs::symlink_metadata(&path)?.is_dir() {
                    d.delete_tree(&path)?;
                } else {
                    std::fs::remove_file(&path)?;
                }
            }
            Ok(())
        };
        if wipe().is_err() {
            // Let already-queued background deletions finish before wiping the base under them.
            d.wait_idle();
            delete_tree(sandbox_base)?;
        }
    } else if first_time && sandbox_base.exists() {
        chmod_inaccessible_helpers_writable(sandbox_base);
        let entries: Vec<PathBuf> = std::fs::read_dir(sandbox_base)?
            .collect::<io::Result<Vec<_>>>()?
            .into_iter()
            .map(|e| e.path())
            .collect();
        for entry in entries {
            let trash = sandbox_base.join(format!(
                "stale-trash-{}",
                STALE_TRASH_IDS.fetch_add(1, Ordering::SeqCst)
            ));
            let to_delete = if std::fs::rename(&entry, &trash).is_ok() {
                trash
            } else {
                entry
            };
            if delete_tree(&to_delete).is_err() {
                chmod_inaccessible_helpers_writable(sandbox_base);
                delete_tree(&to_delete)?;
            }
        }
    }
    std::fs::create_dir_all(sandbox_base)?;
    if deleter.is_some() {
        match std::fs::create_dir(sandbox_base.join(crate::tree_deleter::MOVED_TRASH_DIR)) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    let helper_file = sandbox_base.join("inaccessibleHelperFile");
    if std::fs::symlink_metadata(&helper_file).is_err() {
        std::fs::File::create(&helper_file)?;
    }
    let helper_dir = sandbox_base.join("inaccessibleHelperDir");
    if std::fs::symlink_metadata(&helper_dir).is_err() {
        std::fs::create_dir_all(&helper_dir)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&helper_file, std::fs::Permissions::from_mode(0o000))?;
        std::fs::set_permissions(&helper_dir, std::fs::Permissions::from_mode(0o000))?;
    }
    Ok(())
}

fn chmod_inaccessible_helpers_writable(sandbox_base: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = sandbox_base.join("inaccessibleHelperDir");
        if std::fs::symlink_metadata(&dir).is_ok() {
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let file = sandbox_base.join("inaccessibleHelperFile");
        if std::fs::symlink_metadata(&file).is_ok() {
            let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    let _ = sandbox_base;
}

/// `SandboxHelpers.mountAdditionalPaths`: resolves `(source, target)` pairs from
/// `--sandbox_add_mount_pair` (relative sources under `sandbox_exec_root`, later source wins for
/// the same target) into `(target, source)` bind-mount entries.
pub fn resolve_additional_mounts(
    mount_pairs: &[(String, String)],
    sandbox_exec_root: &Path,
) -> Result<Vec<(String, String)>, String> {
    let mut ordered_targets: Vec<String> = Vec::new();
    let mut target_to_source: HashMap<String, String> = HashMap::new();
    for (src_raw, dst_raw) in mount_pairs {
        if src_raw.is_empty() || dst_raw.is_empty() {
            return Err("Mount path must not be empty".to_string());
        }
        let dst_pf = PathFragment::create(dst_raw);
        if !dst_pf.is_absolute() {
            return Err(format!(
                "Mount target '{dst_raw}' must be an absolute path."
            ));
        }
        let src_path = if Path::new(src_raw).is_absolute() {
            PathBuf::from(PathFragment::create(src_raw).path_string())
        } else {
            let rel = PathFragment::create(src_raw);
            sandbox_exec_root.join(rel.path_string())
        };
        let dst_norm = dst_pf.path_string().to_string();
        if !target_to_source.contains_key(&dst_norm) {
            ordered_targets.push(dst_norm.clone());
        }
        target_to_source.insert(dst_norm, src_path.to_string_lossy().into_owned());
    }
    Ok(ordered_targets
        .into_iter()
        .filter_map(|t| target_to_source.remove(&t).map(|s| (t, s)))
        .collect())
}

/// Replaces every symlink below `dir` that resolves outside `root` by a copy of its target.
/// Links that stay inside `root` and dangling links are left alone.
fn copy_external_symlinks(dir: &Path, root: &Path) -> io::Result<()> {
    let root_canon = std::fs::canonicalize(root)?;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            let Ok(target) = std::fs::canonicalize(&path) else {
                continue;
            };
            if target.starts_with(&root_canon) {
                continue;
            }
            // Windows directory symlinks are removed with `remove_dir`.
            std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir(&path))?;
            materialize_hardlinked_input(&target, &path, true)?;
        } else if ft.is_dir() {
            copy_external_symlinks(&path, root)?;
        }
    }
    Ok(())
}

/// `HardlinkedSandboxedSpawn.copyFile`: resolves symlinks, hardlinks regular files (falling back
/// to a full file copy when hardlinking fails or `force_copy_for_debug` is true), and recursively
/// walks directories hardlinking each child.
fn materialize_hardlinked_input(
    src: &Path,
    dest: &Path,
    force_copy_for_debug: bool,
) -> io::Result<()> {
    materialize_hardlinked_input_in(src, dest, force_copy_for_debug, &mut Vec::new())
}

/// `ancestors` holds the (resolved source, destination) directories being copied. A link back to
/// one of them (a cycle) is recreated as a relative symlink to that destination instead of
/// recursing forever.
fn materialize_hardlinked_input_in(
    src: &Path,
    dest: &Path,
    force_copy_for_debug: bool,
    ancestors: &mut Vec<(PathBuf, PathBuf)>,
) -> io::Result<()> {
    let resolved = io_context(std::fs::canonicalize(src), "resolving sandbox input", src)?;
    let md = io_context(
        std::fs::metadata(&resolved),
        "reading sandbox input",
        &resolved,
    )?;
    if md.is_dir() {
        if let Some((_, ancestor_dest)) = ancestors.iter().find(|(r, _)| *r == resolved) {
            #[cfg(unix)]
            {
                let from = dest.parent().unwrap_or(dest);
                let mut rel = PathBuf::new();
                let common = from
                    .components()
                    .zip(ancestor_dest.components())
                    .take_while(|(a, b)| a == b)
                    .count();
                for _ in from.components().skip(common) {
                    rel.push("..");
                }
                for c in ancestor_dest.components().skip(common) {
                    rel.push(c);
                }
                if rel.as_os_str().is_empty() {
                    rel.push(".");
                }
                std::os::unix::fs::symlink(rel, dest)?;
            }
            #[cfg(not(unix))]
            let _ = ancestor_dest;
            return Ok(());
        }
        std::fs::create_dir_all(dest)?;
        ancestors.push((resolved.clone(), dest.to_path_buf()));
        for entry in std::fs::read_dir(&resolved)? {
            let entry = entry?;
            let child_src = entry.path();
            let child_dst = dest.join(entry.file_name());
            materialize_hardlinked_input_in(
                &child_src,
                &child_dst,
                force_copy_for_debug,
                ancestors,
            )?;
        }
        ancestors.pop();
        Ok(())
    } else if md.is_file() {
        if force_copy_for_debug || std::fs::hard_link(&resolved, dest).is_err() {
            io_context(
                std::fs::copy(&resolved, dest),
                "copying sandbox input",
                &resolved,
            )?;
        }
        Ok(())
    } else {
        Ok(())
    }
}

/// `SpawnExecutionContext.getId()`: a counter that lives as long as the server (bazel's sandbox
/// directories are `<base>/<runner>/<id>`), not per command.
static SPAWN_EXECUTION_IDS: AtomicU64 = AtomicU64::new(1);

pub struct SandboxRunner {
    pub kind: SandboxKind,
    pub exec_root: PathBuf,
    pub sandbox_base: PathBuf,
    pub options: SandboxOptions,
    pub client_env: BTreeMap<String, String>,
    pub kill_delay: Duration,
    always_writable: BTreeSet<String>,
    always_writable_error: Option<String>,
    inaccessible_helper_file: Option<PathBuf>,
    inaccessible_helper_dir: Option<PathBuf>,
    pub init_warning: Option<String>,
    #[allow(dead_code)]
    next_id: AtomicU64,
    /// Stashed sandbox directories by mnemonic (`SandboxStash`), used with
    /// `--reuse_sandbox_directories`.
    stashes: Arc<Mutex<HashMap<String, Vec<PathBuf>>>>,
    /// In-memory records of the stashed sandboxes that have one, by stash path.
    stash_records: Arc<Mutex<HashMap<PathBuf, StashRecord>>>,
    /// Background updates of stash records still running (the stash is offered for reuse once its
    /// record is up to date).
    stash_updates: Arc<(Mutex<usize>, std::sync::Condvar)>,
    /// Worker threads that bring the records of finished sandboxes up to date.
    stash_updater: OnceLock<std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>>,
    /// `AsynchronousTreeDeleter` (None = `SynchronousTreeDeleter`).
    tree_deleter: Option<Arc<crate::tree_deleter::AsyncTreeDeleter>>,
    /// `VirtualCgroupFactory` of the Linux runner (None when no cgroup limits apply).
    cgroup_factory: Option<crate::cgroups::VirtualCgroupFactory>,
    /// Compiled `--experimental_sandbox_enforce_resources_regexp`.
    enforce_resources: Option<zel_util::java_regex::Regex>,
}

impl SandboxRunner {
    pub fn new(
        kind: SandboxKind,
        exec_root: &Path,
        sandbox_base: &Path,
        options: SandboxOptions,
        client_env: BTreeMap<String, String>,
        kill_delay: Option<Duration>,
    ) -> Self {
        let (always_writable, always_writable_error) = if kind == SandboxKind::Darwin {
            match Self::always_writable_dirs(&client_env) {
                Ok(set) => (set, None),
                Err(e) => (BTreeSet::new(), Some(e.to_string())),
            }
        } else {
            (BTreeSet::new(), None)
        };
        let (inaccessible_helper_file, inaccessible_helper_dir, init_warning) =
            if kind == SandboxKind::Linux && !options.block_paths.is_empty() {
                crate::linux::create_inaccessible_helpers(sandbox_base, &options.block_paths)
            } else {
                (None, None, None)
            };
        let tree_deleter = (options.async_tree_delete_idle_threads > 0).then(|| {
            crate::tree_deleter::shared_for(
                &sandbox_base.join(crate::tree_deleter::MOVED_TRASH_DIR),
            )
        });
        // `LinuxSandboxedSpawnRunner`: `sandbox_<id>.scope` cgroups under the
        // `blaze_<pid>_spawns.slice` cgroup, limited by `getLimits()`. The slice is only created
        // when some limit is positive (otherwise every spawn would get the NULL cgroup anyway).
        let cgroup_limits: BTreeMap<String, f64> = if options.use_new_cgroup_implementation {
            options.limits.clone()
        } else {
            // The old implementation only supports the memory controller and ignores
            // `--experimental_sandbox_limits`.
            options
                .limits
                .get("memory")
                .map(|m| BTreeMap::from([("memory".to_string(), *m)]))
                .unwrap_or_default()
        };
        // `sandboxOptions.enforceResources.matcher().test(mnemonic)`: a full match of the (DOTALL-less) regex.
        // The legacy cgroup implementation (`CgroupsInfo`) only supports a memory limit and never enforces
        // per-spawn resources.
        let enforce_resources = (options.use_new_cgroup_implementation
            && !options.enforce_resources_regexp.is_empty())
        .then(|| zel_util::java_regex::Regex::new(&options.enforce_resources_regexp).ok())
        .flatten();
        let enforcing = enforce_resources.is_some();
        let cgroup_factory = (kind == SandboxKind::Linux
            && (enforcing || cgroup_limits.values().any(|v| *v > 0.0)))
        .then(|| {
            crate::cgroups::VirtualCgroupFactory::new(
                "sandbox_",
                crate::cgroups::instance(),
                cgroup_limits,
                false,
            )
        });
        Self {
            kind,
            exec_root: exec_root.to_path_buf(),
            sandbox_base: sandbox_base.to_path_buf(),
            options,
            client_env,
            kill_delay: kill_delay.unwrap_or(Duration::from_millis(DEFAULT_KILL_DELAY_MS)),
            always_writable,
            always_writable_error,
            inaccessible_helper_file,
            inaccessible_helper_dir,
            init_warning,
            next_id: AtomicU64::new(1),
            stashes: Arc::new(Mutex::new(HashMap::new())),
            stash_records: Arc::new(Mutex::new(HashMap::new())),
            stash_updates: Arc::new((Mutex::new(0), std::sync::Condvar::new())),
            stash_updater: OnceLock::new(),
            tree_deleter,
            cgroup_factory,
            enforce_resources,
        }
    }

    /// `--experimental_sandbox_async_tree_delete_idle_threads` this runner was created with.
    pub fn async_tree_delete_idle_threads(&self) -> usize {
        self.options.async_tree_delete_idle_threads
    }

    /// `TreeDeleter.deleteTree`: asynchronous when `--experimental_sandbox_async_tree_delete_idle_threads`
    /// is positive, synchronous otherwise.
    fn delete_sandbox_tree(&self, path: &Path) -> io::Result<()> {
        match &self.tree_deleter {
            Some(d) => d.delete_tree(path),
            None => delete_tree(path),
        }
    }

    /// Whether finished sandboxes are stashed for reuse. Bazel only stashes the symlink-tree
    /// sandboxes; the hermetic (hardlink) and Windows sandboxes are always rebuilt.
    fn reuse_enabled(&self) -> bool {
        self.options.reuse_sandbox_directories
            && !self.options.debug
            && !self.options.use_hermetic_linux_sandbox
            && self.kind != SandboxKind::Windows
    }

    fn stash_root(&self) -> PathBuf {
        self.sandbox_base.join("sandbox_stash")
    }

    /// `SandboxStash.takeStashedSandbox`: moves a stashed sandbox for `mnemonic` to `dest`.
    fn take_stashed_sandbox(&self, mnemonic: &str, dest: &Path) -> (bool, Option<StashRecord>) {
        if !self.reuse_enabled() {
            return (false, None);
        }
        loop {
            let Some(stash) = self
                .stashes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_mut(mnemonic)
                .and_then(std::vec::Vec::pop)
            else {
                return (false, None);
            };
            let record = self
                .stash_records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&stash);
            if let Some(parent) = dest.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::rename(&stash, dest).is_ok() {
                return (true, record);
            }
            let _ = self.delete_sandbox_tree(&stash);
        }
    }

    /// `SandboxStash.stashSandbox`: keeps only the execroot tree of the finished sandbox for
    /// the next spawn with the same mnemonic; falls back to deleting it.
    fn stash_or_delete_sandbox(
        &self,
        mnemonic: &str,
        sandbox_path: &Path,
        record: Option<StashRecord>,
    ) -> io::Result<()> {
        if !self.reuse_enabled() {
            return self.delete_sandbox_tree(sandbox_path);
        }
        // Drop per-run files (debug output, statistics, ...), keeping the execroot tree.
        if let Ok(rd) = std::fs::read_dir(sandbox_path) {
            for e in rd.flatten() {
                if e.file_name() != "execroot" {
                    let _ = delete_tree(&e.path());
                }
            }
        }
        let safe: String = mnemonic
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let stash = self
            .stash_root()
            .join(safe)
            .join(STALE_TRASH_IDS.fetch_add(1, Ordering::SeqCst).to_string());
        let moved = stash
            .parent()
            .map(|p| std::fs::create_dir_all(p).is_ok())
            .unwrap_or(false)
            && std::fs::rename(sandbox_path, &stash).is_ok();
        if moved {
            match record {
                // The record is brought up to date (and the stash offered for reuse) off this
                // spawn's path, like Bazel's stash file listing pool.
                Some(mut record) if self.options.inmemory_sandbox_stashes => {
                    let stashes = Arc::clone(&self.stashes);
                    let records = Arc::clone(&self.stash_records);
                    let pending = Arc::clone(&self.stash_updates);
                    let mnemonic = mnemonic.to_string();
                    *pending
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
                    self.run_stash_update(Box::new(move || {
                        let updated = SandboxHelpers::update_content_map(
                            &stash.join("execroot"),
                            record.stamp,
                            &mut record.contents,
                        );
                        match updated {
                            Ok(()) => {
                                records
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .insert(stash.clone(), record);
                                stashes
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .entry(mnemonic)
                                    .or_default()
                                    .push(stash);
                            }
                            // Not trustworthy: the next spawn builds its sandbox from scratch.
                            Err(_) => {
                                let _ = delete_tree(&stash);
                            }
                        }
                        let (count, cv) = &*pending;
                        *count
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) -= 1;
                        cv.notify_all();
                    }));
                }
                _ => self
                    .stashes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .entry(mnemonic.to_string())
                    .or_default()
                    .push(stash),
            }
            Ok(())
        } else {
            self.delete_sandbox_tree(sandbox_path)
        }
    }

    /// Runs `job` on one of a few background threads.
    fn run_stash_update(&self, job: Box<dyn FnOnce() + Send>) {
        let tx = self.stash_updater.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
            let rx = Arc::new(Mutex::new(rx));
            for i in 0..4 {
                let rx = Arc::clone(&rx);
                let _ = std::thread::Builder::new()
                    .name(format!("zel-stash-update-{i}"))
                    .spawn(move || loop {
                        let job = rx
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .recv();
                        match job {
                            Ok(job) => job(),
                            Err(_) => return,
                        }
                    });
            }
            tx
        });
        let _ = tx.send(job);
    }

    /// Blocks until every background stash update has finished.
    pub fn wait_for_stash_updates(&self) {
        let (count, cv) = &*self.stash_updates;
        let mut n = count
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *n > 0 {
            n = cv
                .wait(n)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// `DarwinSandboxedSpawnRunner.getAlwaysWritableDirs`.
    fn always_writable_dirs(client_env: &BTreeMap<String, String>) -> io::Result<BTreeSet<String>> {
        let mut w = BTreeSet::new();
        let mut add = |p: &Path| -> io::Result<()> {
            if std::fs::symlink_metadata(p).is_ok() {
                let c = std::fs::canonicalize(p)?;
                w.insert(c.to_string_lossy().into_owned());
            }
            Ok(())
        };
        for p in ["/dev", "/tmp", "/private/tmp", "/private/var/tmp"] {
            add(Path::new(p))?;
        }
        for k in ["DARWIN_USER_TEMP_DIR", "DARWIN_USER_CACHE_DIR"] {
            if let Some(v) = client_env.get(k) {
                add(Path::new(v))?;
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            for sub in ["Library/Caches", "Library/Logs", "Library/Developer"] {
                add(&home.join(sub))?;
            }
        }
        Ok(w)
    }

    pub fn name(&self) -> &'static str {
        self.kind.name()
    }

    /// `DockerSandboxedSpawnRunner.getOrCreateCustomizedImage`: builds (once per base image) an
    /// image with a user matching the host uid/gid.
    fn customized_docker_image(
        &self,
        docker: &str,
        image: &str,
        base_name: &str,
        uid: u64,
        gid: u64,
    ) -> Result<String, String> {
        use std::io::Write;
        type ImageSlot = Arc<Mutex<Option<String>>>;
        static IMAGES: OnceLock<Mutex<HashMap<String, ImageSlot>>> = OnceLock::new();
        let slot = IMAGES
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(image.to_string())
            .or_default()
            .clone();
        // Only builds of the same base image wait for each other.
        let mut built_slot = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(built) = built_slot.as_ref() {
            return Ok(built.clone());
        }
        let cmd = crate::docker::customized_image_build_command(docker, image, base_name, uid, gid);
        let mut child = std::process::Command::new(&cmd[0])
            .args(&cmd[1..])
            .envs(&self.client_env)
            .current_dir(&self.exec_root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("Running command {} failed: {e}", cmd.join(" ")))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(crate::docker::customized_image_dockerfile().as_bytes());
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("Running command {} failed: {e}", cmd.join(" ")))?;
        if !out.status.success() {
            return Err(format!(
                "Running command {} failed: {}",
                cmd.join(" "),
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        let built = String::from_utf8_lossy(&out.stdout).trim().to_string();
        *built_slot = Some(built.clone());
        Ok(built)
    }

    /// `AbstractSandboxSpawnRunner.getWritableDirs`.
    fn writable_dirs(
        &self,
        sandbox_exec_root: &Path,
        env: &BTreeMap<String, String>,
    ) -> io::Result<BTreeSet<String>> {
        let mut w = BTreeSet::new();
        let sbx_norm = PathFragment::create(&sandbox_exec_root.to_string_lossy());
        w.insert(sandbox_exec_root.to_string_lossy().into_owned());
        if let Some(r) = resolve(&sandbox_exec_root.to_string_lossy()) {
            w.insert(r);
        }
        let add = |w: &mut BTreeSet<String>, var: &str, value: &str| -> io::Result<()> {
            let raw_pf = if Path::new(value).is_absolute() {
                PathFragment::create(value)
            } else {
                sbx_norm.get_relative(&PathFragment::create(value))
            };
            let p = PathBuf::from(raw_pf.path_string());
            if raw_pf.starts_with(&sbx_norm) {
                // Below the sandbox exec root: already writable, created during sandbox setup.
                w.insert(p.to_string_lossy().into_owned());
            } else if std::fs::symlink_metadata(&p).is_ok() {
                let canon = std::fs::canonicalize(&p)?;
                w.insert(canon.to_string_lossy().into_owned());
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "Cannot resolve symlinks in {var} because it doesn't exist: \"{}\"",
                        p.display()
                    ),
                ));
            }
            Ok(())
        };
        if let Some(t) = env.get("TEST_TMPDIR") {
            add(&mut w, "TEST_TMPDIR", t)?;
        }
        if self.kind == SandboxKind::Windows {
            // Windows local env rewriting sets TEMP/TMP instead of TMPDIR.
            for var in ["TMPDIR", "TEMP", "TMP"] {
                if let Some(t) = env.get(var) {
                    add(&mut w, var, t)?;
                }
            }
        } else {
            let Some(tmpdir) = env.get("TMPDIR") else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "TMPDIR environment variable is not set",
                ));
            };
            add(&mut w, "TMPDIR", tmpdir)?;
        }
        for p in &self.options.writable_paths {
            let path = Path::new(p);
            if !path.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Sandbox writable path is not absolute: {p}"),
                ));
            }
            let canon = std::fs::canonicalize(path)?;
            w.insert(p.clone());
            w.insert(canon.to_string_lossy().into_owned());
        }
        Ok(w)
    }

    /// `SandboxOptions.getInaccessiblePaths` (resolved symlinks where possible).
    fn inaccessible_paths(&self) -> BTreeSet<String> {
        self.options
            .block_paths
            .iter()
            .map(|p| resolve_best_effort(Path::new(p)))
            .collect()
    }

    /// Prepares the sandbox directory (`prepareSpawn` + `createFileSystem`): execroot named like
    /// the real one, expanded/symlinked inputs, created output/writable directories.
    pub fn prepare(
        &self,
        spawn: &Spawn,
        id: u64,
    ) -> io::Result<(SandboxLayout, BTreeMap<String, String>)> {
        self.prepare_with_hooks(spawn, id, &ExecHooks::default())
    }

    fn prepare_with_hooks(
        &self,
        spawn: &Spawn,
        id: u64,
        hooks: &ExecHooks,
    ) -> io::Result<(SandboxLayout, BTreeMap<String, String>)> {
        if let Some(err) = &self.always_writable_error {
            return Err(io::Error::other(err.clone()));
        }
        // Held for the whole setup (input mapping reads and runfiles staging) so a concurrent
        // tool runfiles rebuild cannot remove entries underneath it. Not re-entrant: do not
        // take it again below.
        let _rf_guard = crate::TOOL_RUNFILES_LOCK
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sandbox_path = self.sandbox_base.join(self.name()).join(id.to_string());
        let (reused, stash_contents) = self.take_stashed_sandbox(&spawn.mnemonic, &sandbox_path);
        io_context(
            std::fs::create_dir_all(&sandbox_path),
            "creating sandbox directory",
            &sandbox_path,
        )?;
        // The execroot of the sandboxed process must end with the workspace name.
        let ws_name = self
            .exec_root
            .file_name()
            .map(std::ffi::OsStr::to_os_string)
            .unwrap_or_else(|| "_main".into());
        let sandbox_exec_root = sandbox_path.join("execroot").join(ws_name);
        io_context(
            std::fs::create_dir_all(&sandbox_exec_root),
            "creating sandbox exec root",
            &sandbox_exec_root,
        )?;
        let env = io_context(
            rewrite_local_env_for_current_os(&spawn.env, &self.client_env, &spawn.execution_info),
            "rewriting local environment for sandbox",
            &sandbox_path,
        )?;

        let mut writable = self.always_writable.clone();
        let extra = io_context(
            self.writable_dirs(&sandbox_exec_root, &env),
            "resolving writable sandbox directories",
            &sandbox_exec_root,
        )?;
        writable.extend(extra.iter().cloned());

        let input_map = spawn
            .build_input_mapping(&PathFragment::empty())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let (inputs, empty_dirs) = io_context(
            SandboxHelpers::process_input_files(&input_map, &self.exec_root, hooks.cancel.as_ref()),
            "processing sandbox inputs under",
            &self.exec_root,
        )?;
        let outputs = SandboxHelpers::get_outputs(spawn);

        let mut writable_sandbox_dirs: BTreeSet<PathFragment> = BTreeSet::new();
        for w in &writable {
            if let Ok(rel) = Path::new(w).strip_prefix(&sandbox_exec_root) {
                let pf = PathFragment::create(&rel.to_string_lossy());
                if !pf.is_empty() {
                    writable_sandbox_dirs.insert(pf);
                }
            }
        }
        let mut inputs_to_create: BTreeSet<PathFragment> = BTreeSet::new();
        let mut dirs_to_create: BTreeSet<PathFragment> = BTreeSet::new();
        SandboxHelpers::populate_inputs_and_dirs_to_create(
            &writable_sandbox_dirs,
            &mut inputs_to_create,
            &mut dirs_to_create,
            inputs.files.keys().chain(inputs.symlinks.keys()),
            &outputs,
        );
        for d in empty_dirs {
            if !d.is_empty() {
                dirs_to_create.insert(d);
            }
        }
        // The record relies on change times, which only Unix provides.
        let record_wanted =
            cfg!(unix) && self.options.inmemory_sandbox_stashes && self.reuse_enabled();
        // The directories the setup creates, for the record kept for the next reuse.
        let created_dirs: BTreeSet<PathFragment> = if record_wanted {
            dirs_to_create.clone()
        } else {
            BTreeSet::new()
        };
        if reused {
            // `cleanExisting`: keep still-valid entries of the stashed tree, drop the rest. With
            // an in-memory record of the stash the tree is not listed: the record says what is
            // in it (see `SandboxHelpers::update_content_map`).
            if let Some(root) = sandbox_exec_root.parent() {
                io_context(
                    SandboxHelpers::clean_existing(
                        root,
                        &inputs,
                        &mut inputs_to_create,
                        &mut dirs_to_create,
                        &sandbox_exec_root,
                        stash_contents.as_ref().map(|r| &r.contents),
                        hooks.cancel.as_ref(),
                    ),
                    "reusing stashed sandbox under",
                    &sandbox_exec_root,
                )?;
            }
        }
        io_context(
            SandboxHelpers::create_directories(
                &dirs_to_create,
                &sandbox_exec_root,
                true,
                hooks.cancel.as_ref(),
            ),
            "creating sandbox input/output directories under",
            &sandbox_exec_root,
        )?;
        let use_hardlinks =
            self.kind == SandboxKind::Linux && self.options.use_hermetic_linux_sandbox;
        let mut hermetic_file_snapshots = Vec::new();
        for fragment in &inputs_to_create {
            if hooks.is_cancelled() {
                return Err(cancelled_error());
            }
            let dest = sandbox_exec_root.join(fragment.path_string());
            if let Some(file_dest) = inputs.files.get(fragment) {
                match file_dest {
                    Some(src) => {
                        if self.kind == SandboxKind::Docker {
                            // `CopyingSandboxedSpawn`: the container cannot follow host symlinks.
                            materialize_hardlinked_input(src, &dest, true)?;
                        } else if use_hardlinks {
                            if !inputs.virtual_inputs.contains_key(fragment) {
                                if let Ok(canon) = std::fs::canonicalize(src) {
                                    if let Ok(md) = std::fs::metadata(&canon) {
                                        if md.is_file() {
                                            hermetic_file_snapshots.push(HermeticInputSnapshot {
                                                path: canon,
                                                size: md.len(),
                                                modified: md.modified().ok(),
                                            });
                                        }
                                    }
                                }
                            }
                            materialize_hardlinked_input(src, &dest, self.options.debug)?;
                        } else {
                            #[cfg(unix)]
                            io_context(
                                std::os::unix::fs::symlink(src, &dest),
                                "linking sandbox input",
                                &dest,
                            )?;
                            #[cfg(windows)]
                            {
                                let linked = if src.is_dir() {
                                    std::os::windows::fs::symlink_dir(src, &dest).is_ok()
                                } else {
                                    std::os::windows::fs::symlink_file(src, &dest).is_ok()
                                };
                                if !linked {
                                    if src.is_dir() {
                                        // `std::fs::copy` cannot copy directories; fall back to a junction.
                                        zel_vfs::create_directory_junction_or_symlink(src, &dest)?;
                                    } else {
                                        std::fs::copy(src, &dest)?;
                                    }
                                }
                            }
                            #[cfg(not(any(unix, windows)))]
                            std::fs::copy(src, &dest)?;
                        }
                    }
                    None => {
                        io_context(
                            std::fs::write(&dest, b""),
                            "writing empty sandbox input",
                            &dest,
                        )?;
                    }
                }
            } else if let Some(symlink_dest) = inputs.symlinks.get(fragment) {
                #[cfg(unix)]
                io_context(
                    std::os::unix::fs::symlink(symlink_dest.path_string(), &dest),
                    "linking sandbox symlink input",
                    &dest,
                )?;
                #[cfg(windows)]
                {
                    let target = Path::new(symlink_dest.path_string());
                    // Resolve against the link's location in the real exec root: the sandbox tree is
                    // populated incrementally and may be nested differently.
                    let resolved = if target.is_relative() {
                        self.exec_root
                            .join(fragment.path_string())
                            .parent()
                            .map(|p| p.join(target))
                            .unwrap_or_else(|| target.to_path_buf())
                    } else {
                        target.to_path_buf()
                    };
                    let linked = if resolved.is_dir() {
                        std::os::windows::fs::symlink_dir(target, &dest).is_ok()
                    } else {
                        std::os::windows::fs::symlink_file(target, &dest).is_ok()
                    };
                    if !linked {
                        if resolved.is_file() {
                            std::fs::copy(&resolved, &dest)?;
                        } else {
                            // Never silently replace an unresolved symlink input with an empty file.
                            return Err(io::Error::new(
                                io::ErrorKind::NotFound,
                                format!(
                                    "cannot stage symlink input {} -> {}: symlink creation failed and the target is not a file",
                                    dest.display(),
                                    target.display()
                                ),
                            ));
                        }
                    }
                }
                #[cfg(not(any(unix, windows)))]
                let _ = symlink_dest;
            }
        }
        // Stage `<tool>.runfiles` trees (and `.runfiles_manifest`) for tool executables into the sandbox.
        // What this adds beyond the inputs, for the in-memory record of the stash.
        // Whether the record can describe the sandbox exactly; if not, reuse cleans from disk.
        let mut record_exact = !matches!(self.kind, SandboxKind::Docker)
            && !inputs
                .files
                .keys()
                .chain(inputs.symlinks.keys())
                .any(zel_vfs::PathFragment::contains_uplevel_references)
            && !created_dirs
                .iter()
                .any(zel_vfs::PathFragment::contains_uplevel_references);
        let mut extra_dirs: Vec<String> = Vec::new();
        let mut extra_links: Vec<(String, PathBuf)> = Vec::new();
        for t in &spawn.tool_inputs {
            let ps = t.path_string();
            let rf_rel = format!("{ps}.runfiles");
            let rf_src = self.exec_root.join(&rf_rel);
            if rf_src.is_dir() {
                let rf_dest = sandbox_exec_root.join(&rf_rel);
                io_context(
                    stage_runfiles_dir(&rf_src, &rf_dest),
                    "staging runfiles tree",
                    &rf_dest,
                )?;
                // The files inside a staged runfiles tree are not recorded.
                record_exact = false;
                extra_dirs.push(rf_rel);
            }
            let mf_rel = format!("{ps}.runfiles_manifest");
            let mf_src = self.exec_root.join(&mf_rel);
            if mf_src.is_file() {
                let mf_dest = sandbox_exec_root.join(&mf_rel);
                if let Some(p) = mf_dest.parent() {
                    std::fs::create_dir_all(p)?;
                }
                if let Some(parent) = PathFragment::create(&mf_rel).parent_directory() {
                    extra_dirs.push(parent.path_string().to_string());
                }
                extra_links.push((mf_rel, mf_src.clone()));
                if std::fs::symlink_metadata(&mf_dest).is_err() {
                    #[cfg(unix)]
                    let _ = std::os::unix::fs::symlink(&mf_src, &mf_dest);
                    #[cfg(windows)]
                    if std::os::windows::fs::symlink_file(&mf_src, &mf_dest).is_err() {
                        let _ = std::fs::copy(&mf_src, &mf_dest);
                    }
                    #[cfg(not(any(unix, windows)))]
                    let _ = std::fs::copy(&mf_src, &mf_dest);
                }
            }
        }
        if self.kind == SandboxKind::Docker {
            // The container only mounts the sandbox exec root, so links to host paths (symlink
            // inputs, tool runfiles, manifests) would dangle; replace them by copies.
            io_context(
                copy_external_symlinks(&sandbox_exec_root, &sandbox_exec_root),
                "copying symlinked sandbox inputs",
                &sandbox_exec_root,
            )?;
        }
        let stash_record = (record_wanted && record_exact).then(|| {
            let mut contents =
                SandboxHelpers::create_content_map(&sandbox_exec_root, &inputs, &outputs);
            let ws = sandbox_exec_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("_main")
                .to_string();
            if let Some(root) = contents.dir_map.get_mut(&ws) {
                for d in &created_dirs {
                    if !d.is_empty() && !d.contains_uplevel_references() {
                        root.insert_dir(d);
                    }
                }
                for d in &extra_dirs {
                    if !d.is_empty() {
                        root.insert_dir(&PathFragment::create(d));
                    }
                }
                for (link, target) in &extra_links {
                    root.insert_file(
                        &PathFragment::create(link),
                        Some(PathFragment::create(&target.to_string_lossy())),
                    );
                }
            }
            StashRecord {
                contents,
                // Taken after the setup, as the change times of what it created are older.
                stamp: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default(),
            }
        });
        Ok((
            SandboxLayout {
                sandbox_path,
                sandbox_exec_root,
                writable_dirs: writable,
                outputs,
                hermetic_file_snapshots,
                stash_record: Arc::new(Mutex::new(stash_record)),
            },
            env,
        ))
    }

    /// `SandboxHelpers.moveOutputs`.
    #[allow(dead_code)]
    fn move_outputs(&self, spawn: &Spawn, sandbox_exec_root: &Path) -> io::Result<()> {
        let outputs = SandboxHelpers::get_outputs(spawn);
        SandboxHelpers::move_outputs(&outputs, sandbox_exec_root, &self.exec_root)
    }

    /// Runs `spawn` in a fresh sandbox.
    /// `shouldAllowNetwork(buildOptions) || Spawns.requiresNetwork(spawn, default)`.
    fn allow_network(&self, spawn: &Spawn) -> bool {
        self.options.force_allow_network
            || requires_network(spawn, self.options.default_allow_network)
    }

    /// Per-spawn cgroup limits: the spawn's requested resources when its mnemonic fully matches
    /// `--experimental_sandbox_enforce_resources_regexp`, otherwise none (the factory defaults apply).
    pub fn spawn_cgroup_limits(&self, spawn: &Spawn) -> BTreeMap<String, f64> {
        match &self.enforce_resources {
            Some(re) if re.full_match(&spawn.mnemonic) => spawn.local_resources.0.clone(),
            _ => BTreeMap::new(),
        }
    }

    pub fn exec(&self, spawn: &Spawn) -> io::Result<SpawnResult> {
        self.exec_with(spawn, &crate::ExecHooks::default())
    }

    /// [`Self::exec`] with dynamic-execution hooks: the process is killed when `hooks.cancel`
    /// is raised and `hooks.lock_outputs` is consulted after the process exited and before its
    /// outputs are moved out of the sandbox (`stopConcurrentSpawns` in `AbstractSandboxSpawnRunner`).
    pub fn exec_with(&self, spawn: &Spawn, hooks: &crate::ExecHooks) -> io::Result<SpawnResult> {
        let id = SPAWN_EXECUTION_IDS.fetch_add(1, Ordering::SeqCst);
        let mk = |status, code, stdout: Vec<u8>, stderr: Vec<u8>| SpawnResult {
            status,
            exit_code: code,
            stdout,
            stderr,
            runner_name: self.name().to_string(),
            ..Default::default()
        };
        let parsed_timeout = match spawn.parse_timeout() {
            Ok(t) => t,
            Err(msg) => {
                let mut r = mk(
                    SpawnStatus::InvalidTimeout,
                    1,
                    Vec::new(),
                    format!("{msg}\n").into_bytes(),
                );
                r.failure_message = Some(msg);
                return Ok(r);
            }
        };
        if spawn.argv.is_empty() {
            return Ok(mk(
                SpawnStatus::ExecutionFailed,
                1,
                Vec::new(),
                b"empty command line\n".to_vec(),
            ));
        }

        if !spawn.runfiles_trees.is_empty() {
            if let Some(updater) = &hooks.runfiles_updater {
                updater.update_runfiles(&self.exec_root, &spawn.runfiles_trees)?;
            } else {
                RunfilesTreeUpdater::new()
                    .update_runfiles(&self.exec_root, &spawn.runfiles_trees)?;
            }
        }

        let prepare_span = zel_util::phase_timing::span("spawn.sandbox_prepare");
        let (layout, env) = io_context(
            self.prepare_with_hooks(spawn, id, hooks),
            "preparing sandbox",
            &self.sandbox_base.join(self.name()).join(id.to_string()),
        )?;
        drop(prepare_span);
        if matches!(parsed_timeout, Some(s) if s < 0) {
            if !self.options.debug {
                self.delete_sandbox_tree(&layout.sandbox_path)?;
            }
            return Ok(mk(SpawnStatus::Timeout, 142, Vec::new(), Vec::new()));
        }
        let timeout_dur = parsed_timeout
            .filter(|&s| s > 0)
            .map(|s| Duration::from_secs(s as u64));
        let graceful = spawn
            .execution_info
            .contains_key("supports-graceful-termination")
            || self.options.process_wrapper_graceful_sigterm;
        let stats_path = layout.sandbox_path.join("stats.out");
        let mut argv = spawn.argv.clone();
        let mut debug_output: Option<String> = None;
        let mut linux_sandbox_used = false;
        let mut windows_sandbox_used = false;
        let pw_bin = self
            .options
            .process_wrapper_path
            .clone()
            .or_else(|| spawn.process_wrapper_path.clone())
            .or_else(|| {
                if matches!(self.kind, SandboxKind::ProcessWrapper | SandboxKind::Darwin) {
                    find_process_wrapper_binary(&self.exec_root)
                } else {
                    None
                }
            });
        let mut external_pw_used = false;
        if self.kind == SandboxKind::ProcessWrapper {
            if let Some(pw) = pw_bin.as_deref() {
                let b = PwCommandLineBuilder {
                    wrapper: pw.to_string(),
                    args: argv,
                    timeout: timeout_dur,
                    kill_delay: Some(spawn.kill_delay.unwrap_or(self.kill_delay)),
                    stats_path: Some(stats_path.to_string_lossy().into_owned()),
                    graceful_sigterm: graceful,
                    ..Default::default()
                };
                argv = b.build();
                external_pw_used = true;
            }
        } else if self.kind == SandboxKind::Darwin {
            let config = layout.sandbox_path.join("sandbox.sb");
            let allow_net = self.allow_network(spawn);
            let darwin_writable: BTreeSet<String> = layout
                .writable_dirs
                .iter()
                .map(|p| resolve_best_effort(Path::new(p)))
                .collect();
            let darwin_stats_path = resolve_best_effort(&stats_path);
            let text = darwin_sandbox_config(
                &darwin_writable,
                &self.inaccessible_paths(),
                allow_net,
                Some(&darwin_stats_path),
            );
            io_context(
                std::fs::write(&config, text),
                "writing darwin sandbox profile",
                &config,
            )?;
            if let Some(pw) = pw_bin.as_deref() {
                let b = PwCommandLineBuilder {
                    wrapper: pw.to_string(),
                    args: argv,
                    timeout: timeout_dur,
                    kill_delay: Some(spawn.kill_delay.unwrap_or(self.kill_delay)),
                    stats_path: Some(stats_path.to_string_lossy().into_owned()),
                    graceful_sigterm: graceful,
                    ..Default::default()
                };
                argv = b.build();
                external_pw_used = true;
            }
            let mut full = vec![
                SANDBOX_EXEC.to_string(),
                "-f".to_string(),
                config.to_string_lossy().into_owned(),
            ];
            full.extend(argv);
            argv = full;
        } else if self.kind == SandboxKind::Linux {
            let user_mounts = match resolve_additional_mounts(
                &self.options.mount_pairs,
                &layout.sandbox_exec_root,
            ) {
                Ok(m) => m,
                Err(msg) => {
                    if !self.options.debug {
                        let _ = self.delete_sandbox_tree(&layout.sandbox_path);
                    }
                    let mut r = mk(
                        SpawnStatus::ExecutionFailed,
                        1,
                        Vec::new(),
                        format!("{msg}\n").into_bytes(),
                    );
                    r.failure_message = Some(msg);
                    return Ok(r);
                }
            };
            if let Err(msg) = crate::linux::validate_bind_mounts(&user_mounts) {
                if !self.options.debug {
                    let _ = self.delete_sandbox_tree(&layout.sandbox_path);
                }
                let mut r = mk(
                    SpawnStatus::ExecutionFailed,
                    1,
                    Vec::new(),
                    format!("{msg}\n").into_bytes(),
                );
                r.failure_message = Some(msg);
                return Ok(r);
            }
            let ls_bin = self
                .options
                .linux_sandbox_path
                .clone()
                .or_else(|| find_linux_sandbox_binary(&self.exec_root));
            if let Some(ls_bin) = ls_bin {
                let mut writable = layout.writable_dirs.clone();
                if let Some(shm) = resolve("/dev/shm") {
                    writable.insert(shm);
                } else {
                    writable.insert("/dev/shm".to_string());
                }
                writable.insert("/tmp".to_string());

                let has_explicit_tmp_mount = user_mounts.iter().any(|(t, _)| t == "/tmp");
                let has_tmp_tmpfs = self.options.tmpfs_paths.iter().any(|p| p == "/tmp");
                let use_hermetic_tmp = !self.options.use_hermetic_linux_sandbox
                    && !has_explicit_tmp_mount
                    && !has_tmp_tmpfs;

                let mut bind_mounts = Vec::new();
                if use_hermetic_tmp {
                    let hermetic_tmp = layout.sandbox_path.join("_hermetic_tmp");
                    std::fs::create_dir_all(&hermetic_tmp)?;
                    let mut seen_mounts = BTreeSet::new();
                    let mut tmp_roots = vec![self.sandbox_base.clone(), self.exec_root.clone()];
                    for w in &writable {
                        tmp_roots.push(PathBuf::from(w));
                    }
                    // The execroot contains symlinks into the workspace and into local
                    // external repositories; inputs of the sandbox symlink through them via
                    // absolute paths. When those targets live under /tmp they must stay
                    // visible despite the hermetic /tmp (otherwise `sh_test` fails with 127).
                    tmp_roots.extend(cached_execroot_symlink_targets(&self.exec_root));
                    for p in &tmp_roots {
                        if let Ok(rel) = p.strip_prefix("/tmp") {
                            if let Some(first) = rel.components().next() {
                                let first_s = first.as_os_str().to_string_lossy();
                                if !first_s.is_empty() && seen_mounts.insert(first_s.to_string()) {
                                    let src = format!("/tmp/{first_s}");
                                    let dst = hermetic_tmp.join(&*first_s);
                                    if std::fs::metadata(&src).is_ok_and(|m| !m.is_dir()) {
                                        // A plain file directly under /tmp needs a file mount point.
                                        let _ = std::fs::File::create(&dst);
                                    } else {
                                        std::fs::create_dir_all(&dst)?;
                                    }
                                    bind_mounts.push((dst.to_string_lossy().into_owned(), src));
                                }
                            }
                        }
                    }
                    for (target, source) in &user_mounts {
                        if let Ok(rel) = Path::new(target).strip_prefix("/tmp") {
                            let rewritten = hermetic_tmp.join(rel);
                            if let Some(p) = rewritten.parent() {
                                std::fs::create_dir_all(p)?;
                            }
                            if std::fs::metadata(source).is_ok_and(|m| m.is_dir()) {
                                std::fs::create_dir_all(&rewritten)?;
                            } else if !rewritten.exists() {
                                let _ = std::fs::File::create(&rewritten);
                            }
                            bind_mounts
                                .push((rewritten.to_string_lossy().into_owned(), source.clone()));
                        } else {
                            bind_mounts.push((target.clone(), source.clone()));
                        }
                    }
                    for tp in &self.options.tmpfs_paths {
                        if let Ok(rel) = Path::new(tp).strip_prefix("/tmp") {
                            std::fs::create_dir_all(hermetic_tmp.join(rel))?;
                        }
                    }
                    bind_mounts.push((
                        "/tmp".to_string(),
                        hermetic_tmp.to_string_lossy().into_owned(),
                    ));
                } else {
                    bind_mounts.extend(user_mounts);
                }

                if let (Some(helper_file), Some(helper_dir)) = (
                    &self.inaccessible_helper_file,
                    &self.inaccessible_helper_dir,
                ) {
                    for blocked in self.inaccessible_paths() {
                        if let Ok(md) = std::fs::metadata(&blocked) {
                            let src = if md.is_dir() {
                                helper_dir.to_string_lossy().into_owned()
                            } else {
                                helper_file.to_string_lossy().into_owned()
                            };
                            bind_mounts.push((blocked, src));
                        }
                    }
                }

                let mut b = crate::linux::LinuxSandboxCommandLineBuilder::new(&ls_bin);
                b.add_execution_info(&spawn.execution_info);
                if graceful {
                    b.sigint_sends_sigterm = true;
                }
                b.writable_files_and_directories = writable.into_iter().collect();
                b.tmpfs_directories = self.options.tmpfs_paths.clone();
                b.bind_mounts = bind_mounts;
                b.use_fake_hostname = self.options.fake_hostname;
                b.enable_pseudoterminal = self.options.explicit_pseudoterminal;
                if !self.allow_network(spawn) {
                    b.create_network_namespace = crate::linux::NetworkNamespace::NetnsWithLoopback;
                }
                b.kill_delay = Some(spawn.kill_delay.unwrap_or(self.kill_delay));
                if self.options.debug {
                    b.sandbox_debug_path = Some(
                        layout
                            .sandbox_path
                            .join("debug.out")
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                b.timeout = timeout_dur;
                if spawn.execution_info.contains_key("requires-fakeroot") {
                    b.use_fake_root = true;
                } else if self.options.fake_username {
                    b.use_fake_username = true;
                }
                if self.options.use_hermetic_linux_sandbox {
                    b.hermetic_sandbox_path =
                        Some(layout.sandbox_path.to_string_lossy().into_owned());
                    b.working_directory =
                        Some(layout.sandbox_exec_root.to_string_lossy().into_owned());
                }
                b.statistics_path = Some(stats_path.to_string_lossy().into_owned());
                if let Some(f) = &self.cgroup_factory {
                    // `LinuxSandboxedSpawnRunner`: the spawn's own resource request is enforced as its cgroup
                    // limits when its mnemonic matches `--experimental_sandbox_enforce_resources_regexp`.
                    let spawn_limits = self.spawn_cgroup_limits(spawn);
                    let cg = io_context(
                        f.create(id, &spawn_limits),
                        "creating sandbox cgroup",
                        &layout.sandbox_path,
                    )?;
                    b.cgroups_dirs = cg
                        .paths()
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect();
                }
                if let Ok(built) = b.build_for_command(&argv) {
                    argv = built;
                    linux_sandbox_used = true;
                    if self.options.debug {
                        if let Ok(interactive) =
                            b.build_for_command(&["/bin/sh".to_string(), "-i".to_string()])
                        {
                            debug_output = Some(interactive.join("\0"));
                        }
                    }
                }
            }
        }
        if self.kind == SandboxKind::Windows {
            // The helper has no network isolation option, so refuse to run a spawn that needs it
            // instead of silently leaving the network enabled.
            if !self.allow_network(spawn) {
                if !self.options.debug {
                    let _ = self.delete_sandbox_tree(&layout.sandbox_path);
                }
                let msg = "windows-sandbox cannot disable network access (block-network or --nosandbox_default_allow_network); use another strategy".to_string();
                let mut r = mk(
                    SpawnStatus::ExecutionFailed,
                    1,
                    Vec::new(),
                    format!("{msg}\n").into_bytes(),
                );
                r.failure_message = Some(msg);
                return Ok(r);
            }
            if let Some(bin) = self.options.windows_sandbox_path.clone() {
                let b = WindowsSandboxCommandLineBuilder {
                    binary: bin,
                    working_directory: Some(
                        layout.sandbox_exec_root.to_string_lossy().into_owned(),
                    ),
                    timeout: timeout_dur,
                    kill_delay: Some(spawn.kill_delay.unwrap_or(self.kill_delay)),
                    writable_paths: layout.writable_dirs.iter().cloned().collect(),
                    // Sandbox inputs are links into the real exec root and output base.
                    readable_paths: {
                        let mut r = vec![self.exec_root.to_string_lossy().into_owned()];
                        if let Some(ob) = self.exec_root.parent().and_then(|p| p.parent()) {
                            r.push(ob.to_string_lossy().into_owned());
                        }
                        r
                    },
                    blocked_paths: self.inaccessible_paths().into_iter().collect(),
                    debug: self.options.debug,
                };
                argv = b.build(&argv);
                windows_sandbox_used = true;
            }
        }
        let mut docker_container: Option<String> = None;
        if self.kind == SandboxKind::Docker {
            let fail = |msg: String| {
                let mut r = mk(
                    SpawnStatus::ExecutionFailed,
                    1,
                    Vec::new(),
                    format!("{msg}\n").into_bytes(),
                );
                r.failure_message = Some(msg);
                r
            };
            let cleanup = |this: &Self| {
                if !this.options.debug {
                    let _ = this.delete_sandbox_tree(&layout.sandbox_path);
                }
            };
            let Some(docker) = self.options.docker_client.clone() else {
                cleanup(self);
                return Ok(fail("docker client not found".to_string()));
            };
            let props: Vec<(String, String)> = spawn
                .execution_info
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let label = spawn.execution_platform.clone().unwrap_or_default();
            let image = match crate::docker::container_image_from_properties(&props, &label) {
                Ok(Some(image)) => image,
                Ok(None) => self.options.docker_image.clone(),
                Err(msg) => {
                    cleanup(self);
                    return Ok(fail(msg));
                }
            };
            if image.is_empty() {
                cleanup(self);
                return Ok(fail(format!(
                    "Cannot execute {} mnemonic with Docker, because no image could be found in the exec_properties of the platform and no default image was set via --experimental_docker_image",
                    spawn.mnemonic
                )));
            }
            #[cfg(unix)]
            // SAFETY: `getuid`/`getgid` have no preconditions.
            let (uid, gid) = unsafe { (u64::from(getuid()), u64::from(getgid())) };
            #[cfg(not(unix))]
            let (uid, gid) = (0u64, 0u64);
            let base_name = self
                .exec_root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let image = if self.options.docker_use_customized_images
                && cfg!(target_os = "linux")
                && (uid != 0 || gid != 0)
            {
                match self.customized_docker_image(&docker, &image, &base_name, uid, gid) {
                    Ok(i) => i,
                    Err(msg) => {
                        cleanup(self);
                        return Ok(fail(msg));
                    }
                }
            } else {
                image
            };
            let name = format!(
                "zel-{}-{}-{}",
                std::process::id(),
                id,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            );
            let mut container_env = env.clone();
            container_env.insert("TMPDIR".to_string(), "/tmp".to_string());
            let b = crate::docker::DockerCommandLineBuilder {
                process_wrapper: pw_bin.clone().unwrap_or_default(),
                docker_client: docker,
                image_name: image,
                command_arguments: argv.clone(),
                sandbox_exec_root: layout.sandbox_exec_root.to_string_lossy().into_owned(),
                environment_variables: container_env,
                timeout: timeout_dur,
                create_network_namespace: !self.allow_network(spawn),
                uuid: Some(name.clone()),
                // Docker on Linux maps the host uid/gid; elsewhere (and for root) none is set.
                uid: if cfg!(target_os = "linux") { uid } else { 0 },
                gid: if cfg!(target_os = "linux") { gid } else { 0 },
                command_id: String::new(),
                privileged: self.options.docker_privileged,
                additional_mounts: self
                    .options
                    .mount_pairs
                    .iter()
                    .map(|(source, target)| {
                        let source = if Path::new(source).is_absolute() {
                            source.clone()
                        } else {
                            layout
                                .sandbox_exec_root
                                .join(source)
                                .to_string_lossy()
                                .into_owned()
                        };
                        let target = if target.starts_with('/') {
                            target.clone()
                        } else {
                            format!(
                                "{}/{target}",
                                crate::docker::exec_root_inside_docker(&base_name)
                            )
                        };
                        (source, target)
                    })
                    .collect(),
            };
            argv = b.build();
            external_pw_used = pw_bin.is_some();
            docker_container = Some(name);
        }
        let use_external_timeout = linux_sandbox_used || external_pw_used || windows_sandbox_used;
        let opt = ProcessWrapperOptions {
            graceful_sigterm: graceful,
            timeout_secs: if use_external_timeout {
                0.0
            } else {
                timeout_dur.map(|d| d.as_secs_f64()).unwrap_or(0.0)
            },
            kill_delay_secs: spawn.kill_delay.unwrap_or(self.kill_delay).as_secs_f64(),
            stats_path: if use_external_timeout {
                None
            } else {
                Some(stats_path.to_string_lossy().into_owned())
            },
            args: argv.clone(),
            cancel: hooks.cancel.clone(),
            cancel_with_sigterm: use_external_timeout,
            close_stdin: true,
            stream_out: hooks
                .stream_out
                .clone()
                .map(process_wrapper::StreamOutCallback),
            ..Default::default()
        };
        let cwd = layout.sandbox_exec_root.to_string_lossy().into_owned();
        let run_env = if self.kind == SandboxKind::Docker {
            // The docker client needs the client environment ($HOME, $PATH, ...) to authenticate.
            &self.client_env
        } else {
            &env
        };
        let process_span = zel_util::phase_timing::span("spawn.process");
        let outcome = process_wrapper::run(&opt, Some(run_env), Some(&cwd));
        drop(process_span);
        if let (Some(name), Some(docker)) = (&docker_container, &self.options.docker_client) {
            // `--rm` only covers the start phase; a killed `docker run` can leave a created container.
            if let Some(cmd) = crate::docker::cleanup_command(docker, std::slice::from_ref(name)) {
                let _ = std::process::Command::new(&cmd[0])
                    .args(&cmd[1..])
                    .envs(&self.client_env)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
        // `verifyPostCondition`: remove the spawn's cgroup right away (Linux caps the number of
        // memory controllers at 65535).
        if let Some(f) = &self.cgroup_factory {
            f.remove(id);
        }
        if matches!(&outcome, Ok(o) if o.cancelled) {
            if !self.options.debug {
                self.delete_sandbox_tree(&layout.sandbox_path)?;
            }
            return Err(crate::cancelled_error());
        }
        let mut result = match outcome {
            Ok(o) => {
                let is_ext_timeout = use_external_timeout
                    && timeout_dur
                        .map(|t| {
                            o.wall.as_secs_f64() + 0.1 >= t.as_secs_f64()
                                && matches!(
                                    o.termination,
                                    Termination::Exited(142 | 137 | 143) | Termination::Signaled(_)
                                )
                        })
                        .unwrap_or(false);
                let post_wall_timeout = timeout_dur.is_some_and(|t| o.wall > t);
                let timed_out = o.timed_out || is_ext_timeout || post_wall_timeout;
                let (status, mut code) = match o.termination {
                    _ if timed_out => (SpawnStatus::Timeout, 142),
                    Termination::Exited(0) => (SpawnStatus::Success, 0),
                    t => (SpawnStatus::NonZeroExit, t.exit_code()),
                };
                let mut stderr = o.stderr;
                if code == 71 {
                    let text = String::from_utf8_lossy(&stderr).to_string();
                    if let Some(rest) = text.strip_prefix("sandbox-exec: execvp() of '") {
                        if let Some((prog, err)) = rest.split_once("' failed: ") {
                            stderr = format!(
                                "src/main/tools/process-wrapper-legacy.cc:80: \"execvp({prog}, ...)\": {err}"
                            )
                            .into_bytes();
                            code = 1;
                        }
                    }
                }
                let mut r = mk(status, code, o.stdout, stderr);
                r.wall_time_ms = o.wall.as_millis() as u64;
                r.usage = o.usage;
                r
            }
            // `AbstractSandboxSpawnRunner`: the wrapper subprocess failed to start. Errors raised
            // while it ran, and failures to exec the action itself through the in-process
            // wrapper, keep the legacy shape below.
            Err(e)
                if process_wrapper::is_start_failure(&e)
                    && (linux_sandbox_used || external_pw_used) =>
            {
                let msg = e.to_string();
                let msg = msg.split(" (os error").next().unwrap_or(&msg);
                let mut text = format!("Action failed to execute: java.io.IOException: {msg}\n");
                let dbg = sandbox_debug_output(&layout.sandbox_path, debug_output.as_deref());
                if !dbg.is_empty() {
                    text.push_str("Sandbox debug output:\n");
                    text.push_str(&dbg);
                    text.push('\n');
                }
                let mut r = mk(
                    SpawnStatus::ExecutionFailed,
                    -1,
                    Vec::new(),
                    text.into_bytes(),
                );
                r.failure_message = Some(format!(
                    "Sandbox execution failed: {msg}{}",
                    if self.options.debug {
                        ""
                    } else {
                        "\n\nUse --sandbox_debug to see verbose messages from the sandbox and retain the sandbox build root for debugging"
                    }
                ));
                r
            }
            Err(e) => {
                let prog = spawn.argv.first().map(String::as_str).unwrap_or("");
                let msg = e.to_string();
                let msg = msg.split(" (os error").next().unwrap_or(&msg);
                mk(
                    SpawnStatus::NonZeroExit,
                    1,
                    Vec::new(),
                    format!("src/main/tools/process-wrapper-legacy.cc:80: \"execvp({prog}, ...)\": {msg}\n").into_bytes(),
                )
            }
        };
        if let Err(e) = verify_hermetic_inputs_unchanged(&layout.hermetic_file_snapshots) {
            if !self.options.debug {
                let _ = self.delete_sandbox_tree(&layout.sandbox_path);
            }
            return Err(e);
        }
        // `stopConcurrentSpawns`: the dynamic-execution branch that gets here first wins.
        if hooks.is_cancelled() || !hooks.lock(result.exit_code) {
            if !self.options.debug {
                self.delete_sandbox_tree(&layout.sandbox_path)?;
            }
            return Err(crate::cancelled_error());
        }
        // Outputs are copied back even when the command failed; IO errors propagate as execution exceptions.
        let move_span = zel_util::phase_timing::span("spawn.move_outputs");
        let move_res = SandboxHelpers::move_outputs(
            &layout.outputs,
            &layout.sandbox_exec_root,
            &self.exec_root,
        );
        drop(move_span);
        if let Err(e) = move_res {
            if !self.options.debug {
                let _ = self.delete_sandbox_tree(&layout.sandbox_path);
            }
            return Err(io::Error::new(
                e.kind(),
                format!(
                    "moving outputs out of sandbox {}: {e}",
                    layout.sandbox_path.display()
                ),
            ));
        }
        if result.status == SpawnStatus::Success {
            let missing: Vec<String> = spawn
                .mandatory_outputs()
                .filter(|o| {
                    std::fs::symlink_metadata(self.exec_root.join(o.path_string())).is_err()
                })
                .map(|o| o.path_string().to_string())
                .collect();
            if !missing.is_empty() {
                result.status = SpawnStatus::MissingOutputs;
                result.missing = missing;
            }
        }
        let mut display_argv = spawn.argv.clone();
        if self.options.debug {
            display_argv = argv;
            if linux_sandbox_used {
                let dbg_file = layout.sandbox_path.join("debug.out");
                let dbg_content = std::fs::read_to_string(&dbg_file).unwrap_or_default();
                let interactive_args: Vec<String> = debug_output
                    .take()
                    .map(|s| s.split('\0').map(str::to_string).collect())
                    .unwrap_or_default();
                let mut combined = String::new();
                if !dbg_content.is_empty() {
                    combined.push_str(&dbg_content);
                    combined.push('\n');
                }
                if !interactive_args.is_empty() {
                    combined.push_str("Run this command to start an interactive shell in an identical sandboxed environment:\n");
                    combined.push_str(&format_interactive_debug_command(
                        &interactive_args,
                        &env,
                        &cwd,
                    ));
                }
                if !combined.is_empty() {
                    debug_output = Some(combined);
                }
            }
        }
        result.executed_command = Some(crate::ExecutedCommand {
            argv: display_argv,
            env,
            cwd,
            debug_output,
        });
        if !self.options.debug {
            let _cleanup = zel_util::phase_timing::span("spawn.sandbox_cleanup");
            io_context(
                self.stash_or_delete_sandbox(
                    &spawn.mnemonic,
                    &layout.sandbox_path,
                    layout
                        .stash_record
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take(),
                ),
                "deleting sandbox directory",
                &layout.sandbox_path,
            )?;
        }
        Ok(result)
    }

    /// `cleanupSandboxBase`: removes the per-runner directory and inaccessible helpers.
    pub fn cleanup_sandbox_base(&self) -> io::Result<()> {
        let root = self.sandbox_base.join(self.name());
        if root.exists() {
            for e in std::fs::read_dir(&root)? {
                let p = e?.path();
                self.delete_sandbox_tree(&p)?;
            }
            let _ = std::fs::remove_dir(&root);
        }
        self.wait_for_stash_updates();
        self.stashes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.stash_records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        if self.cgroup_factory.is_some() {
            // `cleanupSandboxBase`: `VirtualCgroup.deleteInstance()`.
            crate::cgroups::delete_instance();
        }
        let _ = delete_tree(&self.stash_root());
        chmod_inaccessible_helpers_writable(&self.sandbox_base);
        let _ = delete_tree(&self.sandbox_base.join("inaccessibleHelperDir"));
        let _ = delete_tree(&self.sandbox_base.join("inaccessibleHelperFile"));
        let _ = std::fs::remove_dir(&self.sandbox_base);
        Ok(())
    }
}

fn stage_runfiles_dir(src_dir: &Path, dest_dir: &Path) -> io::Result<()> {
    io_context(
        std::fs::create_dir_all(dest_dir),
        "stage: create_dir_all",
        dest_dir,
    )?;
    for entry in io_context(std::fs::read_dir(src_dir), "stage: read_dir", src_dir)? {
        let entry = io_context(entry, "stage: next entry of", src_dir)?;
        let name = entry.file_name();
        let src = entry.path();
        let dest = dest_dir.join(&name);
        let md = io_context(std::fs::symlink_metadata(&src), "stage: stat", &src)?;
        if md.is_dir() {
            stage_runfiles_dir(&src, &dest)?;
        } else if std::fs::symlink_metadata(&dest).is_err() {
            #[cfg(unix)]
            {
                let target = if md.file_type().is_symlink() {
                    std::fs::read_link(&src).unwrap_or_else(|_| src.clone())
                } else {
                    src
                };
                io_context(
                    std::os::unix::fs::symlink(&target, &dest),
                    "stage: symlink",
                    &dest,
                )?;
            }
            #[cfg(windows)]
            {
                let target = if md.file_type().is_symlink() {
                    std::fs::read_link(&src).unwrap_or_else(|_| src.clone())
                } else {
                    src.clone()
                };
                let resolved = if target.is_relative() {
                    src.parent()
                        .map(|p| p.join(&target))
                        .unwrap_or_else(|| target.clone())
                } else {
                    target.clone()
                };
                let linked = if resolved.is_dir() {
                    std::os::windows::fs::symlink_dir(&target, &dest).is_ok()
                } else {
                    std::os::windows::fs::symlink_file(&target, &dest).is_ok()
                };
                if !linked {
                    if resolved.is_file() {
                        std::fs::copy(&resolved, &dest)?;
                    } else {
                        std::fs::write(&dest, b"")?;
                    }
                }
            }
            #[cfg(not(any(unix, windows)))]
            {
                if src.is_file() {
                    std::fs::copy(&src, &dest)?;
                } else {
                    std::fs::write(&dest, b"")?;
                }
            }
        }
    }
    Ok(())
}

/// `AbstractSandboxSpawnRunner.getSandboxDebugOutput`: the non-empty contents of `debug.out`.
fn sandbox_debug_output(sandbox_path: &Path, interactive: Option<&str>) -> String {
    let mut parts = Vec::new();
    if let Ok(bytes) = std::fs::read(sandbox_path.join("debug.out")) {
        if !bytes.is_empty() {
            parts.push(String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    if let Some(i) = interactive.filter(|i| !i.is_empty()) {
        parts.push(i.replace('\0', " "));
    }
    parts.join("\n")
}

/// Host-native lexical normalization (drops `.` and empty segments, folds `..`), like
/// `FileSystem.getPath`; unlike `PathFragment`, applies no Windows rules on Unix hosts.
fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut stack: Vec<Component> = Vec::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                // `/..` is `/` (a bare drive prefix like `C:` is drive-relative, so keep `..`).
                Some(Component::RootDir) => {}
                _ => stack.push(c),
            },
            other => stack.push(other),
        }
    }
    stack.iter().map(|c| c.as_os_str()).collect()
}

/// `SandboxModule.computeSandboxBase`: `<output_base>/sandbox`, or
/// `<resolved --sandbox_base>/<product>-sandbox.<sha256(output_base)>`.
pub fn compute_sandbox_base(output_base: &str, sandbox_base_opt: &str) -> PathBuf {
    if sandbox_base_opt.is_empty() {
        PathBuf::from(output_base).join("sandbox")
    } else {
        let dir = format!(
            "bazel-sandbox.{}",
            zel_util::sha256::hex_digest(output_base.as_bytes())
        );
        // `getPath(options.sandboxBase).resolveSymbolicLinks()`, except on macOS where Bazel
        // leaves the path alone (https://github.com/bazelbuild/bazel/issues/13766).
        // `fileSystem.getPath` lexically normalizes `.`/`..`/`//` in either case.
        let normalized = normalize_lexically(Path::new(sandbox_base_opt));
        let normalized = normalized.as_path();
        let base = if cfg!(target_os = "macos") {
            normalized.to_path_buf()
        } else {
            std::fs::canonicalize(normalized).unwrap_or_else(|_| normalized.to_path_buf())
        };
        base.join(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zel-sbx2-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    fn spawn(script: &str, inputs: &[&str], outputs: &[&str]) -> Spawn {
        Spawn {
            mnemonic: "Genrule".into(),
            owner_label: "//:x".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            env: BTreeMap::new(),
            inputs: inputs.iter().map(|s| PathFragment::create(s)).collect(),
            outputs: outputs
                .iter()
                .map(|s| ExecPath::from_fragment(PathFragment::create(s)))
                .collect(),
            execution_info: BTreeMap::new(),
            ..Default::default()
        }
    }

    #[test]
    fn enforce_resources_regexp_selects_per_spawn_limits() {
        let runner = |re: &str, new_impl: bool| {
            let d = tmp("enforce-res");
            SandboxRunner::new(
                SandboxKind::Linux,
                &d,
                &d.join("base"),
                SandboxOptions {
                    enforce_resources_regexp: re.to_string(),
                    use_new_cgroup_implementation: new_impl,
                    ..Default::default()
                },
                BTreeMap::new(),
                None,
            )
        };
        let mut sp = spawn("true", &[], &[]);
        sp.mnemonic = "TestRunner".into();
        sp.local_resources = crate::LocalResources(BTreeMap::from([
            ("cpu".to_string(), 3.0),
            ("memory".to_string(), 10.0),
        ]));
        // The regex must match the whole mnemonic (`Matcher.matches`).
        let r = runner("Test.*", true);
        assert_eq!(r.spawn_cgroup_limits(&sp), sp.local_resources.0);
        assert!(r.cgroup_factory.is_some());
        assert!(runner("Test", true).spawn_cgroup_limits(&sp).is_empty());
        sp.mnemonic = "Genrule".into();
        assert!(runner("Test.*", true).spawn_cgroup_limits(&sp).is_empty());
        // Unset: nothing enforced, and no factory is needed without default limits.
        let none = runner("", true);
        sp.mnemonic = "TestRunner".into();
        assert!(none.spawn_cgroup_limits(&sp).is_empty());
        assert!(none.cgroup_factory.is_none());
        // The legacy cgroup implementation never enforces per-spawn resources.
        assert!(runner("Test.*", false).cgroup_factory.is_none());
        let mut legacy = runner("Test.*", false);
        legacy.options.limits.insert("memory".into(), 64.0);
        assert!(legacy.spawn_cgroup_limits(&sp).is_empty());
    }

    #[test]
    fn mount_pair_converter() {
        assert_eq!(parse_mount_pair("/a").unwrap(), ("/a".into(), "/a".into()));
        assert_eq!(
            parse_mount_pair("/a:/b").unwrap(),
            ("/a".into(), "/b".into())
        );
        assert_eq!(
            parse_mount_pair("/a\\:x:/b").unwrap(),
            ("/a:x".into(), "/b".into())
        );
        assert!(parse_mount_pair("/a::/b")
            .unwrap_err()
            .contains("contains one or more empty paths"));
        assert!(parse_mount_pair("/a:/b:/c")
            .unwrap_err()
            .starts_with("Input must be a single path"));
        assert!(parse_mount_pair("").unwrap_err().contains("empty paths"));
    }

    #[test]
    fn darwin_config_matches_bazel_format() {
        let w: BTreeSet<String> = ["/w/a".to_string(), "/w/b\"q".to_string()].into();
        let b: BTreeSet<String> = ["/blocked".to_string()].into();
        let cfg = darwin_sandbox_config(&w, &b, false, Some("/s/stats.out"));
        let want = "(version 1)\n(debug deny)\n(allow default)\n(allow process-exec (with no-sandbox) (literal \"/bin/ps\"))\n\
(deny network*)\n(allow network-inbound (local ip \"localhost:*\"))\n\
(allow network* (remote ip \"localhost:*\"))\n(allow network* (remote unix-socket))\n\
(deny file-write*)\n(allow file-write*\n    (subpath \"/w/a\")\n    (subpath \"/w/b\\\"q\")\n    (literal \"/s/stats.out\")\n)\n\
(deny file-read*\n    (subpath \"/blocked\")\n)\n";
        assert_eq!(cfg, want);
        let open = darwin_sandbox_config(&w, &BTreeSet::new(), true, None);
        assert!(!open.contains("deny network"));
        assert!(!open.contains("deny file-read"));
        assert!(!open.contains("literal \"/s"));
    }

    #[test]
    fn local_env_tmpdir_rewrite() {
        let mut env = BTreeMap::new();
        env.insert("TMPDIR".to_string(), "/spawn".to_string());
        env.insert("A".to_string(), "b".to_string());
        let r = rewrite_local_env(&env, &BTreeMap::new());
        assert_eq!(r["TMPDIR"], "/tmp");
        assert_eq!(r["A"], "b");
        let mut c = BTreeMap::new();
        let abs = if cfg!(windows) {
            r"C:\var\x\T\"
        } else {
            "/var/x/T/"
        };
        c.insert("TMPDIR".to_string(), abs.to_string());
        assert_eq!(rewrite_local_env(&env, &c)["TMPDIR"], abs);
    }

    #[test]
    fn sandbox_base_computation() {
        assert_eq!(
            compute_sandbox_base("/ob", ""),
            PathBuf::from("/ob/sandbox")
        );
        let p = compute_sandbox_base("/ob", "/dev/shm");
        assert_eq!(p.parent(), Some(Path::new("/dev/shm")));
        let name = p.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("bazel-sandbox."), "{name}");
        assert_eq!(name.len(), "bazel-sandbox.".len() + 64);
    }

    #[test]
    fn sandbox_base_normalizes_dot_segments() {
        let p = compute_sandbox_base("/ob", "/nonexistent-zel/a/../b/./c");
        assert_eq!(p.parent(), Some(Path::new("/nonexistent-zel/b/c")));
        assert_eq!(
            normalize_lexically(Path::new("../../d/./x/..")),
            PathBuf::from("../../d")
        );
        assert_eq!(normalize_lexically(Path::new("/../a")), PathBuf::from("/a"));
        #[cfg(unix)]
        {
            let p = compute_sandbox_base("/ob", "/nonexistent-zel/a\\b");
            assert_eq!(p.parent(), Some(Path::new("/nonexistent-zel/a\\b")));
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn sandbox_base_resolves_symlinks_and_uses_sha256() {
        let root = tmp("sbase");
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let p = compute_sandbox_base("/ob", link.to_str().unwrap());
        assert_eq!(p.parent(), Some(real.as_path()));
        let want = format!("bazel-sandbox.{}", zel_util::sha256::hex_digest(b"/ob"));
        assert_eq!(p.file_name().unwrap().to_string_lossy(), want);
    }

    #[test]
    fn force_allow_network_overrides_block_network() {
        let mut s = spawn("true", &[], &[]);
        s.execution_info
            .insert("block-network".into(), String::new());
        assert!(!requires_network(&s, true));
        let r = SandboxRunner::new(
            SandboxKind::ProcessWrapper,
            Path::new("/x"),
            Path::new("/y"),
            SandboxOptions {
                force_allow_network: true,
                ..Default::default()
            },
            BTreeMap::new(),
            None,
        );
        assert!(r.allow_network(&s));
    }

    #[cfg(unix)]
    #[test]
    fn sandboxed_run_only_sees_declared_inputs_and_moves_outputs() {
        let root = tmp("run");
        let er = root.join("execroot/ws");
        std::fs::create_dir_all(er.join("pkg")).unwrap();
        std::fs::write(er.join("pkg/in.txt"), "data").unwrap();
        std::fs::write(er.join("pkg/undeclared.txt"), "secret").unwrap();
        let base = root.join("sandbox");
        let r = SandboxRunner::new(
            SandboxKind::ProcessWrapper,
            &er,
            &base,
            SandboxOptions::default(),
            BTreeMap::new(),
            None,
        );
        let s = spawn(
            "cat pkg/in.txt > out/o.txt; test ! -e pkg/undeclared.txt && echo hidden >> out/o.txt; pwd >> out/o.txt",
            &["pkg/in.txt"],
            &["out/o.txt"],
        );
        let res = r.exec(&s).unwrap();
        assert_eq!(
            res.status,
            SpawnStatus::Success,
            "{:?}",
            String::from_utf8_lossy(&res.stderr)
        );
        assert_eq!(res.runner_name, "processwrapper-sandbox");
        let out = std::fs::read_to_string(er.join("out/o.txt")).unwrap();
        assert!(out.starts_with("datahidden\n"), "{out}");
        assert!(
            out.trim_end().ends_with("/ws"),
            "execroot must end with the workspace name: {out}"
        );
        // The sandbox dir is deleted after the action.
        assert!(!base.join("processwrapper-sandbox/1").exists());
        // The input symlink was not followed to modify the original.
        assert_eq!(
            std::fs::read_to_string(er.join("pkg/in.txt")).unwrap(),
            "data"
        );
    }

    #[cfg(unix)]
    #[test]
    fn docker_runner_copies_inputs_and_runs_through_the_docker_client() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp("docker");
        let er = root.join("execroot/ws");
        std::fs::create_dir_all(er.join("pkg")).unwrap();
        std::fs::write(er.join("pkg/in.txt"), "data").unwrap();
        let fake = root.join("docker");
        std::fs::write(
            &fake,
            "#!/bin/sh\necho \"$@\" >> \"$DOCKER_LOG\"\n[ \"$1\" = rm ] && exit 0\nshift\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -v) [ -z \"$HOST\" ] && HOST=${2%%:*}; shift 2;;\n    -e|-w|-u|-l) shift 2;;\n    --name) shift 2; shift; break;;\n    *) shift;;\n  esac\ndone\ncd \"$HOST\" && exec \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = root.join("docker.log");
        let r = SandboxRunner::new(
            SandboxKind::Docker,
            &er,
            &root.join("sandbox"),
            SandboxOptions {
                docker_client: Some(fake.to_string_lossy().into_owned()),
                docker_image: "img:1".into(),
                docker_use_customized_images: false,
                default_allow_network: false,
                ..Default::default()
            },
            BTreeMap::from([("DOCKER_LOG".to_string(), log.to_string_lossy().into_owned())]),
            None,
        );
        let s = spawn(
            "cat pkg/in.txt > out/o.txt",
            &["pkg/in.txt"],
            &["out/o.txt"],
        );
        let res = r.exec(&s).unwrap();
        assert_eq!(
            res.status,
            SpawnStatus::Success,
            "{:?}",
            String::from_utf8_lossy(&res.stderr)
        );
        assert_eq!(res.runner_name, "docker");
        assert_eq!(
            std::fs::read_to_string(er.join("out/o.txt")).unwrap(),
            "data"
        );
        let logged = std::fs::read_to_string(&log).unwrap();
        let run = logged.lines().next().unwrap();
        assert!(run.starts_with("run --rm --network=none "), "{run}");
        assert!(run.contains(":/execroot/ws -w /execroot/ws "), "{run}");
        assert!(run.contains(" img:1 "), "{run}");
        // The container is removed afterwards in case `docker run` was killed mid-create.
        assert!(
            logged.lines().any(|l| l.starts_with("rm -fv zel-")),
            "{logged}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn external_symlinks_are_copied_and_internal_ones_kept() {
        let root = tmp("extlinks");
        let sb = root.join("sb");
        std::fs::create_dir_all(sb.join("d")).unwrap();
        let host = root.join("host.txt");
        std::fs::write(&host, "x").unwrap();
        std::fs::write(sb.join("inner.txt"), "i").unwrap();
        std::os::unix::fs::symlink(&host, sb.join("d/ext")).unwrap();
        std::os::unix::fs::symlink(sb.join("inner.txt"), sb.join("int")).unwrap();
        std::os::unix::fs::symlink("/no/such/target", sb.join("dangling")).unwrap();
        let ext_dir = root.join("extdir");
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(ext_dir.join("f"), "f").unwrap();
        // A link back to the directory itself must not recurse forever.
        std::os::unix::fs::symlink(&ext_dir, ext_dir.join("loop")).unwrap();
        std::os::unix::fs::symlink(&ext_dir, sb.join("dirlink")).unwrap();
        copy_external_symlinks(&sb, &sb).unwrap();
        assert_eq!(std::fs::read_to_string(sb.join("dirlink/f")).unwrap(), "f");
        // The cyclic name is kept as a link back into the copy.
        assert_eq!(
            std::fs::read_to_string(sb.join("dirlink/loop/f")).unwrap(),
            "f"
        );
        assert!(!std::fs::symlink_metadata(sb.join("d/ext"))
            .unwrap()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(sb.join("d/ext")).unwrap(), "x");
        assert!(std::fs::symlink_metadata(sb.join("int"))
            .unwrap()
            .is_symlink());
        assert!(std::fs::symlink_metadata(sb.join("dangling"))
            .unwrap()
            .is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn docker_runner_requires_an_image() {
        let root = tmp("docker-noimage");
        let er = root.join("execroot/ws");
        std::fs::create_dir_all(&er).unwrap();
        let r = SandboxRunner::new(
            SandboxKind::Docker,
            &er,
            &root.join("sandbox"),
            SandboxOptions {
                docker_client: Some("/bin/false".into()),
                ..Default::default()
            },
            BTreeMap::new(),
            None,
        );
        let res = r.exec(&spawn("true", &[], &[])).unwrap();
        assert_eq!(res.status, SpawnStatus::ExecutionFailed);
        assert!(
            String::from_utf8_lossy(&res.stderr).contains("no image could be found"),
            "{:?}",
            String::from_utf8_lossy(&res.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_debug_keeps_sandbox_dir_and_cleanup_removes_it() {
        let root = tmp("dbg");
        let er = root.join("execroot/ws");
        std::fs::create_dir_all(&er).unwrap();
        let base = root.join("sandbox");
        let opts = SandboxOptions {
            debug: true,
            ..Default::default()
        };
        let r = SandboxRunner::new(
            SandboxKind::ProcessWrapper,
            &er,
            &base,
            opts,
            BTreeMap::new(),
            None,
        );
        let res = r.exec(&spawn("echo hi > o", &[], &["o"])).unwrap();
        assert!(res.is_ok());
        // The sandbox directory is named by the process-wide spawn execution id (not necessarily 1
        // when other tests ran first).
        let cmd = res.executed_command.unwrap();
        let cwd = cmd.cwd;
        assert!(
            cwd.contains("processwrapper-sandbox/") && cwd.ends_with("/execroot/ws"),
            "{cwd}"
        );
        assert!(std::path::Path::new(&cwd).exists());
        assert!(cwd.starts_with(base.to_str().unwrap()), "{cwd}");
        r.cleanup_sandbox_base().unwrap();
        assert!(!base.join("processwrapper-sandbox").exists());
    }

    #[cfg(unix)]
    #[test]
    fn reuse_sandbox_directories_stashes_and_reuses_sandbox() {
        let root = tmp("reuse");
        let er = root.join("execroot/ws");
        std::fs::create_dir_all(er.join("pkg")).unwrap();
        std::fs::write(er.join("pkg/in.txt"), "data").unwrap();
        let base = root.join("sandbox");
        let opts = SandboxOptions {
            reuse_sandbox_directories: true,
            ..Default::default()
        };
        let r = SandboxRunner::new(
            SandboxKind::ProcessWrapper,
            &er,
            &base,
            opts,
            BTreeMap::new(),
            None,
        );
        let sp = spawn(
            "echo hi > out/o.txt; echo stray > stray.txt",
            &["pkg/in.txt"],
            &["out/o.txt"],
        );
        assert!(r.exec(&sp).unwrap().is_ok());
        let stashed: Vec<PathBuf> = r
            .stashes
            .lock()
            .unwrap()
            .values()
            .flatten()
            .cloned()
            .collect();
        assert_eq!(stashed.len(), 1, "finished sandbox should be stashed");
        assert!(stashed[0].starts_with(base.join("sandbox_stash")));
        assert!(stashed[0].join("execroot/ws/pkg/in.txt").exists());
        // The second spawn consumes the stash; stray files from the first run are cleaned.
        let sp2 = spawn(
            "test ! -e stray.txt && echo hi > out/o.txt",
            &["pkg/in.txt"],
            &["out/o.txt"],
        );
        let res = r.exec(&sp2).unwrap();
        assert!(res.is_ok(), "{:?}", String::from_utf8_lossy(&res.stderr));
        assert!(!stashed[0].exists());
        r.cleanup_sandbox_base().unwrap();
        assert!(!base.join("sandbox_stash").exists());
    }

    #[cfg(unix)]
    fn inmemory_runner(root: &Path) -> (SandboxRunner, PathBuf) {
        let er = root.join("execroot/ws");
        std::fs::create_dir_all(er.join("pkg")).unwrap();
        std::fs::write(er.join("pkg/in.txt"), "data").unwrap();
        std::fs::write(er.join("pkg/other.txt"), "other").unwrap();
        let base = root.join("sandbox");
        let opts = SandboxOptions {
            reuse_sandbox_directories: true,
            inmemory_sandbox_stashes: true,
            ..Default::default()
        };
        let r = SandboxRunner::new(
            SandboxKind::ProcessWrapper,
            &er,
            &base,
            opts,
            BTreeMap::new(),
            None,
        );
        (r, base)
    }

    #[test]
    #[cfg(unix)]
    fn inmemory_stash_is_published_after_its_update_and_reused_without_a_scan() {
        let root = tmp("reuse-mem");
        let (r, base) = inmemory_runner(&root);
        let sp = spawn(
            "echo hi > out/o.txt; echo stray > stray.txt; mkdir extra; echo x > extra/f; \
             echo y > pkg/new.txt",
            &["pkg/in.txt", "pkg/other.txt"],
            &["out/o.txt"],
        );
        assert!(r.exec(&sp).unwrap().is_ok());
        r.wait_for_stash_updates();
        let stashed: Vec<PathBuf> = r
            .stashes
            .lock()
            .unwrap()
            .values()
            .flatten()
            .cloned()
            .collect();
        assert_eq!(stashed.len(), 1, "finished sandbox should be stashed");
        assert!(stashed[0].starts_with(base.join("sandbox_stash")));
        assert!(r.stash_records.lock().unwrap().contains_key(&stashed[0]));
        let ws = stashed[0].join("execroot/ws");
        // The update removed what the action added. Inputs made within the slack before the
        // stamp are dropped too (they are recreated on reuse), so they are not asserted.
        assert!(!ws.join("stray.txt").exists());
        assert!(!ws.join("extra").exists());
        assert!(!ws.join("pkg/new.txt").exists());
        // The second spawn needs only one of the two inputs: the other link goes, no stray file
        // is there, and the record is consumed with the stash.
        let sp2 = spawn(
            "test ! -e stray.txt && test ! -e extra && test ! -e pkg/new.txt \
             && test ! -e pkg/other.txt && test -e pkg/in.txt && echo hi > out/o.txt",
            &["pkg/in.txt"],
            &["out/o.txt"],
        );
        let res = r.exec(&sp2).unwrap();
        assert!(res.is_ok(), "{:?}", String::from_utf8_lossy(&res.stderr));
        assert!(!stashed[0].exists());
        r.wait_for_stash_updates();
        assert_eq!(r.stash_records.lock().unwrap().len(), 1);
        r.cleanup_sandbox_base().unwrap();
        assert!(!base.join("sandbox_stash").exists());
    }

    #[test]
    #[cfg(unix)]
    fn update_content_map_applies_the_slack_to_files_too() {
        let root = tmp("update-slack");
        let dir = root.join("execroot");
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        std::os::unix::fs::symlink("/src/a", dir.join("ws/a")).unwrap();
        let mut ws = SandboxContents::default();
        ws.insert_file(
            &PathFragment::create("a"),
            Some(PathFragment::create("/src/a")),
        );
        let mut contents = SandboxContents::default();
        contents.dir_map.insert("ws".to_string(), ws);
        // A stamp right after the link was made: its change time is within the slack, so it
        // cannot be trusted and must be dropped like a changed one.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        SandboxHelpers::update_content_map(&dir, stamp, &mut contents).unwrap();
        assert!(std::fs::symlink_metadata(dir.join("ws/a")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn tool_runfiles_make_the_stash_fall_back_to_disk_cleaning() {
        let root = tmp("reuse-mem-runfiles");
        let (r, _base) = inmemory_runner(&root);
        let er = root.join("execroot/ws");
        std::fs::create_dir_all(er.join("tools/t.runfiles/ws")).unwrap();
        std::fs::write(er.join("tools/t"), "x").unwrap();
        std::fs::write(er.join("tools/t.runfiles/ws/data"), "d").unwrap();
        let mut sp = spawn(
            "echo hi > out/o.txt",
            &["pkg/in.txt", "tools/t"],
            &["out/o.txt"],
        );
        sp.tool_inputs = vec![PathFragment::create("tools/t")];
        assert!(r.exec(&sp).unwrap().is_ok());
        r.wait_for_stash_updates();
        assert!(
            r.stash_records.lock().unwrap().is_empty(),
            "a staged runfiles tree is not described by the record"
        );
        r.cleanup_sandbox_base().unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn inmemory_stash_without_a_record_is_cleaned_from_disk() {
        let root = tmp("reuse-mem-fallback");
        let (r, _base) = inmemory_runner(&root);
        let sp = spawn(
            "echo hi > out/o.txt",
            &["pkg/in.txt", "pkg/other.txt"],
            &["out/o.txt"],
        );
        assert!(r.exec(&sp).unwrap().is_ok());
        r.wait_for_stash_updates();
        let stash = r
            .stashes
            .lock()
            .unwrap()
            .values()
            .flatten()
            .next()
            .cloned()
            .expect("stash");
        // Something appeared in the stash that no record knows about, and the record is gone.
        std::fs::write(stash.join("execroot/ws/late.txt"), "late").unwrap();
        r.stash_records.lock().unwrap().clear();
        let sp2 = spawn(
            "test ! -e late.txt && test ! -e pkg/other.txt && echo hi > out/o.txt",
            &["pkg/in.txt"],
            &["out/o.txt"],
        );
        let res = r.exec(&sp2).unwrap();
        assert!(res.is_ok(), "{:?}", String::from_utf8_lossy(&res.stderr));
        r.cleanup_sandbox_base().unwrap();
    }

    #[test]
    fn update_content_map_keeps_untouched_entries_and_drops_changed_ones() {
        let root = tmp("update-contents");
        let dir = root.join("execroot");
        std::fs::create_dir_all(dir.join("ws/pkg")).unwrap();
        std::fs::create_dir_all(dir.join("ws/quiet")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/src/a", dir.join("ws/pkg/a")).unwrap();
            std::os::unix::fs::symlink("/src/b", dir.join("ws/pkg/b")).unwrap();
            std::os::unix::fs::symlink("/src/q", dir.join("ws/quiet/q")).unwrap();
        }
        let mut contents = SandboxContents::default();
        let mut ws = SandboxContents::default();
        ws.insert_file(
            &PathFragment::create("pkg/a"),
            Some(PathFragment::create("/src/a")),
        );
        ws.insert_file(
            &PathFragment::create("pkg/b"),
            Some(PathFragment::create("/src/b")),
        );
        ws.insert_file(
            &PathFragment::create("quiet/q"),
            Some(PathFragment::create("/src/q")),
        );
        contents.dir_map.insert("ws".to_string(), ws);
        std::thread::sleep(Duration::from_millis(200));
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        // After the stamp: a link is replaced, a file and a directory are added in `pkg`.
        #[cfg(unix)]
        {
            std::fs::remove_file(dir.join("ws/pkg/a")).unwrap();
            std::os::unix::fs::symlink("/elsewhere", dir.join("ws/pkg/a")).unwrap();
        }
        std::fs::write(dir.join("ws/pkg/stray.txt"), "s").unwrap();
        std::fs::create_dir_all(dir.join("ws/pkg/newdir")).unwrap();
        SandboxHelpers::update_content_map(&dir, stamp, &mut contents).unwrap();
        #[cfg(unix)]
        {
            assert!(
                std::fs::symlink_metadata(dir.join("ws/pkg/a")).is_err(),
                "replaced link"
            );
            assert!(
                std::fs::symlink_metadata(dir.join("ws/pkg/b")).is_ok(),
                "untouched link"
            );
            assert!(
                std::fs::symlink_metadata(dir.join("ws/quiet/q")).is_ok(),
                "untouched dir"
            );
        }
        assert!(!dir.join("ws/pkg/stray.txt").exists());
        assert!(!dir.join("ws/pkg/newdir").exists());
        let pkg = &contents.dir_map["ws"].dir_map["pkg"];
        assert!(!pkg.file_map.contains_key("a"));
        #[cfg(unix)]
        assert!(pkg.file_map.contains_key("b"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn writable_dirs_include_tmpdir_test_tmpdir_and_flag_paths() {
        let root = tmp("wd");
        let er = root.join("execroot/ws");
        std::fs::create_dir_all(&er).unwrap();
        let tmpd = root.join("t");
        std::fs::create_dir_all(&tmpd).unwrap();
        let extra = root.join("extra");
        std::fs::create_dir_all(&extra).unwrap();
        let opts = SandboxOptions {
            writable_paths: vec![extra.to_string_lossy().into()],
            ..Default::default()
        };
        let mut ce = BTreeMap::new();
        ce.insert("TMPDIR".to_string(), tmpd.to_string_lossy().into_owned());
        let r = SandboxRunner::new(
            SandboxKind::ProcessWrapper,
            &er,
            &root.join("sb"),
            opts,
            ce.clone(),
            None,
        );
        let env = rewrite_local_env(&BTreeMap::new(), &ce);
        let w = r.writable_dirs(&er, &env).unwrap();
        assert!(w.contains(&er.to_string_lossy().to_string()));
        assert!(w.contains(&tmpd.to_string_lossy().to_string()));
        assert!(w.contains(&extra.to_string_lossy().to_string()));
        // A TEST_TMPDIR that does not exist outside the exec root is an error.
        let mut env2 = env;
        env2.insert("TEST_TMPDIR".into(), "/definitely/not/here".into());
        let e = r.writable_dirs(&er, &env2).unwrap_err();
        assert!(e
            .to_string()
            .contains("Cannot resolve symlinks in TEST_TMPDIR because it doesn't exist"));
    }

    #[cfg(unix)]
    #[test]
    fn missing_input_and_missing_output_are_reported() {
        let root = tmp("mi");
        let er = root.join("execroot/ws");
        std::fs::create_dir_all(&er).unwrap();
        let r = SandboxRunner::new(
            SandboxKind::ProcessWrapper,
            &er,
            &root.join("sb"),
            SandboxOptions::default(),
            BTreeMap::new(),
            None,
        );
        // Missing regular input becomes a dangling symlink in Bazel, so reading it fails in-process.
        let res = r.exec(&spawn("cat nope", &["nope"], &[])).unwrap();
        assert_eq!(res.status, SpawnStatus::NonZeroExit);
        let res = r.exec(&spawn("true", &[], &["o"])).unwrap();
        assert_eq!(res.status, SpawnStatus::MissingOutputs);
        assert_eq!(res.missing, vec!["o"]);
    }

    #[test]
    fn relative_client_tmpdir_is_ignored_and_falls_back_to_tmp() {
        let mut c = BTreeMap::new();
        c.insert("TMPDIR".to_string(), "relative/tmp".to_string());
        let r = rewrite_local_env(&BTreeMap::new(), &c);
        assert_eq!(r["TMPDIR"], "/tmp");
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_helpers_input_nesting_virtual_empty_symlink_and_move_outputs() {
        let root = tmp("helpers");
        let er = root.join("execroot/ws");
        let sbx = root.join("sbx/execroot/ws");
        std::fs::create_dir_all(er.join("dir")).unwrap();
        std::fs::create_dir_all(&sbx).unwrap();
        std::fs::write(er.join("dir/sub.txt"), "s").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/some/target", er.join("sym")).unwrap();

        let mut map = BTreeMap::new();
        // Hierarchical order: dir precedes dir/sub.txt.
        map.insert(
            HierarchicalPath::from("dir"),
            ExpandedInput::File {
                exec_path: PathFragment::create("dir"),
                is_symlink: false,
            },
        );
        map.insert(
            HierarchicalPath::from("dir/sub.txt"),
            ExpandedInput::File {
                exec_path: PathFragment::create("dir/sub.txt"),
                is_symlink: false,
            },
        );
        map.insert(
            HierarchicalPath::from("sym"),
            ExpandedInput::File {
                exec_path: PathFragment::create("sym"),
                is_symlink: true,
            },
        );
        // Nested under a symlink IS kept (unlike non-symlink).
        map.insert(
            HierarchicalPath::from("sym/child"),
            ExpandedInput::File {
                exec_path: PathFragment::create("sym/child"),
                is_symlink: false,
            },
        );
        map.insert(HierarchicalPath::from("empty.txt"), ExpandedInput::Empty);
        map.insert(
            HierarchicalPath::from("emptydir"),
            ExpandedInput::EmptyDirectory(PathFragment::create("emptydir")),
        );
        map.insert(
            HierarchicalPath::from("_bin/tool"),
            ExpandedInput::Virtual(crate::VirtualInput::Bytes {
                exec_path: PathFragment::create("_bin/tool"),
                content: b"#!/bin/sh\n".to_vec(),
                executable: true,
            }),
        );

        let (si, empty_dirs) = SandboxHelpers::process_input_files(&map, &er, None).unwrap();
        assert!(si.files.contains_key(&PathFragment::create("dir")));
        assert!(
            !si.files.contains_key(&PathFragment::create("dir/sub.txt")),
            "nested under non-symlink dropped"
        );
        assert!(
            si.files.contains_key(&PathFragment::create("sym/child")),
            "nested under symlink kept"
        );
        assert_eq!(
            si.files.get(&PathFragment::create("empty.txt")),
            Some(&None)
        );
        assert_eq!(
            si.symlinks.get(&PathFragment::create("sym")),
            Some(&PathFragment::create("/some/target"))
        );
        assert!(empty_dirs.contains(&PathFragment::create("emptydir")));
        assert!(er.join("_bin/tool").exists());

        // Strict create_directories rejects absolute and multi-uplevel paths.
        let abs_set = BTreeSet::from([PathFragment::create("/etc")]);
        assert!(SandboxHelpers::create_directories(&abs_set, &sbx, true, None).is_err());
        let esc_set = BTreeSet::from([PathFragment::create("../../escape")]);
        assert!(SandboxHelpers::create_directories(&esc_set, &sbx, true, None).is_err());
        let ok_sibling = BTreeSet::from([PathFragment::create("../sibling/dir")]);
        assert!(SandboxHelpers::create_directories(&ok_sibling, &sbx, true, None).is_ok());
        assert!(root.join("sbx/execroot/sibling/dir").is_dir());

        // Unreadable output file copy retries after chmod 0644 when rename fails.
        let src_dir = root.join("src_out");
        let dst_dir = root.join("dst_out");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();
        std::fs::write(src_dir.join("ro.txt"), "hello").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                src_dir.join("ro.txt"),
                std::fs::Permissions::from_mode(0o000),
            )
            .unwrap();
            // Make src_dir read-only (0555) so rename() fails with EACCES and triggers copy fallback.
            std::fs::set_permissions(&src_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        let mut outs = SandboxOutputs::default();
        outs.files.insert(
            PathFragment::create("out/ro.txt"),
            PathFragment::create("ro.txt"),
        );
        let res = SandboxHelpers::move_outputs(&outs, &src_dir, &dst_dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&src_dir, std::fs::Permissions::from_mode(0o755));
        }
        res.unwrap();
        assert_eq!(
            std::fs::read_to_string(dst_dir.join("out/ro.txt")).unwrap(),
            "hello"
        );
    }

    #[cfg(unix)]
    #[test]
    fn delete_tree_chmod_retries_mode_000_dir() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp("dt000");
        let locked = root.join("locked");
        std::fs::create_dir_all(locked.join("inner")).unwrap();
        std::fs::write(locked.join("inner/f"), "x").unwrap();
        std::fs::set_permissions(locked.join("inner"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        delete_tree(&locked).unwrap();
        assert!(!locked.exists());
    }

    /// Output trees are read-only (`0555`), including their subdirectories; unlinking an entry
    /// needs write permission on its parent, so `delete_tree` must `chmod` and retry
    /// (`Path.deleteTree`). Root ignores permissions and would hide the bug, so the test skips
    /// itself there.
    #[cfg(unix)]
    #[test]
    fn delete_tree_removes_read_only_directories() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp("dtro");
        let tree = root.join("tree");
        std::fs::create_dir_all(tree.join("a/b")).unwrap();
        std::fs::write(tree.join("top.txt"), "x").unwrap();
        std::fs::write(tree.join("a/f"), "x").unwrap();
        std::fs::write(tree.join("a/b/g"), "x").unwrap();
        for d in [tree.join("a/b"), tree.join("a"), tree.clone()] {
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        // Detect a user that bypasses permission checks (root).
        if std::fs::write(tree.join("probe"), "x").is_ok() {
            eprintln!("running as a user that ignores permissions; skipping");
            for d in [tree.clone(), tree.join("a"), tree.join("a/b")] {
                let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755));
            }
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        delete_tree(&tree).unwrap();
        assert!(!tree.exists());
        // A read-only file's parent that is read-only too (single file output).
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::write(root.join("d/out"), "x").unwrap();
        std::fs::set_permissions(root.join("d"), std::fs::Permissions::from_mode(0o555)).unwrap();
        delete_tree(&root.join("d/out")).unwrap();
        assert!(!root.join("d/out").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn darwin_sandbox_enforces_write_policy_when_supported() {
        if !darwin_sandbox_supported() {
            eprintln!("sandbox-exec unavailable here; skipping");
            return;
        }
        let root = tmp("dar");
        let er = root.join("execroot/ws");
        std::fs::create_dir_all(&er).unwrap();
        let forbidden = std::env::current_dir()
            .unwrap()
            .join("zel-darwin-forbidden-file");
        let r = SandboxRunner::new(
            SandboxKind::Darwin,
            &er,
            &root.join("sb"),
            SandboxOptions::default(),
            BTreeMap::new(),
            None,
        );
        let s = spawn(
            &format!(
                "echo ok > o; echo bad > {} 2>/dev/null || echo blocked > o2",
                forbidden.display()
            ),
            &[],
            &["o", "o2"],
        );
        let res = r.exec(&s).unwrap();
        assert_eq!(
            res.status,
            SpawnStatus::Success,
            "{}",
            String::from_utf8_lossy(&res.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(er.join("o2")).unwrap().trim(),
            "blocked"
        );
        assert!(!forbidden.exists());
    }

    fn darwin_runner(root: &Path, er: &Path, opts: SandboxOptions) -> SandboxRunner {
        SandboxRunner::new(
            SandboxKind::Darwin,
            er,
            &root.join("sb"),
            opts,
            BTreeMap::new(),
            None,
        )
    }

    #[test]
    fn darwin_config_edge_cases() {
        // Backslashes and quotes are escaped; sets are emitted in sorted order, deduplicated.
        let w: BTreeSet<String> = [
            "/w/z".to_string(),
            "/w/a\\b".to_string(),
            "/w/z".to_string(),
        ]
        .into();
        let b: BTreeSet<String> = ["/b/2".to_string(), "/b/1\"".to_string()].into();
        let cfg = darwin_sandbox_config(&w, &b, true, None);
        assert!(
            cfg.contains("    (subpath \"/w/a\\\\b\")\n    (subpath \"/w/z\")\n)\n"),
            "{cfg}"
        );
        assert!(
            cfg.contains(
                "(deny file-read*\n    (subpath \"/b/1\\\"\")\n    (subpath \"/b/2\")\n)\n"
            ),
            "{cfg}"
        );
        // Network stays allowed (no `deny network*`), and the write allowlist always follows
        // the blanket write deny because the last matching rule wins.
        assert!(!cfg.contains("network"), "{cfg}");
        assert!(cfg.find("(deny file-write*)").unwrap() < cfg.find("(allow file-write*").unwrap());
        // Block rules come last so they beat any earlier allow.
        assert!(cfg.find("(allow file-write*").unwrap() < cfg.find("(deny file-read*").unwrap());
        // With nothing writable the allowlist is still well-formed.
        let empty = darwin_sandbox_config(&BTreeSet::new(), &BTreeSet::new(), false, None);
        assert!(
            empty.contains("(deny file-write*)\n(allow file-write*\n)\n"),
            "{empty}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn darwin_prepare_includes_sandbox_writable_paths() {
        let root = tmp("dar-wp");
        let er = root.join("execroot/ws");
        std::fs::create_dir_all(&er).unwrap();
        let extra = root.join("extra");
        std::fs::create_dir_all(&extra).unwrap();
        let opts = SandboxOptions {
            writable_paths: vec![extra.to_string_lossy().into()],
            ..Default::default()
        };
        let r = darwin_runner(&root, &er, opts);
        let (layout, _env) = r.prepare(&spawn("true", &[], &["o"]), 4242).unwrap();
        assert!(
            layout
                .writable_dirs
                .contains(&extra.to_string_lossy().into_owned()),
            "{:?}",
            layout.writable_dirs
        );
    }

    #[test]
    fn darwin_sandbox_block_path_and_writable_path_when_supported() {
        if !darwin_sandbox_supported() {
            eprintln!("sandbox-exec unavailable here; skipping");
            return;
        }
        let root = tmp("dar-bw");
        let er = root.join("execroot/ws");
        std::fs::create_dir_all(&er).unwrap();
        let blocked = root.join("blocked");
        let extra = root.join("extra");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::create_dir_all(&extra).unwrap();
        std::fs::write(blocked.join("secret"), "s").unwrap();
        let opts = SandboxOptions {
            block_paths: vec![blocked.to_string_lossy().into()],
            writable_paths: vec![extra.to_string_lossy().into()],
            ..Default::default()
        };
        let r = darwin_runner(&root, &er, opts);
        let script = format!(
            "cat {b}/secret >/dev/null 2>&1 && echo read > o || echo denied > o; \
             echo w > {e}/f 2>/dev/null && echo wrote > o2 || echo nowrite > o2",
            b = blocked.display(),
            e = extra.display()
        );
        let res = r.exec(&spawn(&script, &[], &["o", "o2"])).unwrap();
        assert_eq!(
            res.status,
            SpawnStatus::Success,
            "{}",
            String::from_utf8_lossy(&res.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(er.join("o")).unwrap().trim(),
            "denied"
        );
        assert_eq!(
            std::fs::read_to_string(er.join("o2")).unwrap().trim(),
            "wrote"
        );
        assert!(extra.join("f").exists());
    }

    #[test]
    fn darwin_sandbox_debug_retains_profile_when_supported() {
        if !darwin_sandbox_supported() {
            eprintln!("sandbox-exec unavailable here; skipping");
            return;
        }
        let root = tmp("dar-dbg");
        let er = root.join("execroot/ws");
        std::fs::create_dir_all(&er).unwrap();
        let opts = SandboxOptions {
            debug: true,
            default_allow_network: false,
            ..Default::default()
        };
        let r = darwin_runner(&root, &er, opts);
        let res = r.exec(&spawn("echo hi > o", &[], &["o"])).unwrap();
        assert!(res.is_ok());
        let cwd = res.executed_command.unwrap().cwd;
        // `<sandbox>/darwin-sandbox/<id>/execroot/ws` -> the profile sits next to `execroot`.
        let profile = Path::new(&cwd)
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("sandbox.sb");
        let text = std::fs::read_to_string(&profile).unwrap();
        assert!(
            text.starts_with("(version 1)\n(debug deny)\n(allow default)\n"),
            "{text}"
        );
        assert!(text.contains("(deny network*)"), "{text}");
        r.cleanup_sandbox_base().unwrap();
        assert!(!root.join("sb/darwin-sandbox").exists());
    }

    #[cfg(unix)]
    #[test]
    fn darwin_sandbox_resolves_symlinked_sandbox_base_paths() {
        let root = tmp("dar-sym");
        let real_root = root.join("real");
        let link_root = root.join("link");
        std::fs::create_dir_all(real_root.join("execroot/ws")).unwrap();
        std::os::unix::fs::symlink(&real_root, &link_root).unwrap();

        let link_er = link_root.join("execroot/ws");
        let link_sb = link_root.join("sb");
        let opts = SandboxOptions {
            block_paths: vec![link_root.join("blocked_missing").to_string_lossy().into()],
            ..Default::default()
        };
        let r = SandboxRunner::new(
            SandboxKind::Darwin,
            &link_er,
            &link_sb,
            opts,
            BTreeMap::new(),
            None,
        );
        let s = spawn("echo ok > bazel-out/p/ok.txt", &[], &["bazel-out/p/ok.txt"]);
        let (layout, _env) = r.prepare(&s, 99999).unwrap();
        let canonical_exec_root = real_root
            .join("sb/darwin-sandbox/99999/execroot/ws")
            .to_string_lossy()
            .into_owned();
        assert!(
            layout.writable_dirs.contains(&canonical_exec_root),
            "canonical sandbox execroot {canonical_exec_root} missing from {:?}",
            layout.writable_dirs
        );
        let stats_resolved = resolve_best_effort(&layout.sandbox_path.join("stats.out"));
        assert_eq!(
            stats_resolved,
            real_root
                .join("sb/darwin-sandbox/99999/stats.out")
                .to_string_lossy()
        );
        assert!(r.inaccessible_paths().contains(
            &real_root
                .join("blocked_missing")
                .to_string_lossy()
                .into_owned()
        ));
        let _ = delete_tree(&layout.sandbox_path);

        if darwin_sandbox_supported() {
            let res = r.exec(&s).unwrap();
            assert_eq!(
                res.status,
                SpawnStatus::Success,
                "{}",
                String::from_utf8_lossy(&res.stderr)
            );
            assert_eq!(
                std::fs::read_to_string(real_root.join("execroot/ws/bazel-out/p/ok.txt"))
                    .unwrap()
                    .trim(),
                "ok"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn self_dispatch_not_active_in_unit_tests_and_materializes_symlinks() {
        // In unit tests (`cargo test`), `zel-client`'s `main()` has not run, so the test harness
        // binary must never be registered or symlinked as `linux-sandbox` / `process-wrapper`.
        assert!(self_dispatch_exe().is_none());

        let root = tmp("self-dispatch");
        let ob_with_install = root.join("ob1");
        let er_with_install = ob_with_install.join("execroot/_main");
        std::fs::create_dir_all(ob_with_install.join("install")).unwrap();
        std::fs::create_dir_all(&er_with_install).unwrap();

        let no_env = format!("ZEL_TEST_NO_ENV_{}", std::process::id());
        assert!(
            find_embedded_tool_with(Some(&er_with_install), "linux-sandbox", &no_env, None, None)
                .is_none(),
            "without registered self_exe, no symlink should be materialized"
        );
        assert!(!ob_with_install.join("install/linux-sandbox").exists());

        // Synthetic `zel` executable path.
        let fake_zel = root.join("bin/zel");
        std::fs::create_dir_all(fake_zel.parent().unwrap()).unwrap();
        std::fs::write(&fake_zel, "#!/bin/sh\nexit 0\n").unwrap();
        crate::set_executable_mode(&fake_zel).unwrap();
        let fake_zel = std::fs::canonicalize(&fake_zel).unwrap();

        // With an initialized `<ob>/install` dir, `find_embedded_tool_with` creates the symlinks
        // inside `<ob>/install/`.
        let ls = find_embedded_tool_with(
            Some(&er_with_install),
            "linux-sandbox",
            &no_env,
            Some(&fake_zel),
            None,
        )
        .expect("linux-sandbox symlink materialized in install dir");
        assert_eq!(
            PathBuf::from(&ls),
            ob_with_install.join("install/linux-sandbox")
        );
        assert_eq!(std::fs::read_link(&ls).unwrap(), fake_zel);

        let pw = find_embedded_tool_with(
            Some(&er_with_install),
            "process-wrapper",
            &no_env,
            Some(&fake_zel),
            None,
        )
        .expect("process-wrapper symlink materialized in install dir");
        assert_eq!(
            PathBuf::from(&pw),
            ob_with_install.join("install/process-wrapper")
        );
        assert_eq!(std::fs::read_link(&pw).unwrap(), fake_zel);

        // When `<ob>/install` does NOT exist yet, do not create a real `install` directory (which
        // would collide with the client's `install` -> `<install_base>` symlink); fall back to the
        // temp dispatch cache directory instead.
        let ob_no_install = root.join("ob2");
        let er_no_install = ob_no_install.join("execroot/_main");
        std::fs::create_dir_all(&er_no_install).unwrap();
        let cached_ls = find_embedded_tool_with(
            Some(&er_no_install),
            "linux-sandbox",
            &no_env,
            Some(&fake_zel),
            None,
        )
        .expect("linux-sandbox symlink materialized in dispatch cache dir");
        assert!(
            !ob_no_install.join("install").exists(),
            "must not create a real install dir before install symlink setup"
        );
        assert_eq!(
            Path::new(&cached_ls).file_name().and_then(|s| s.to_str()),
            Some("linux-sandbox")
        );
        assert_eq!(std::fs::read_link(&cached_ls).unwrap(), fake_zel);
        let cache_dir = Path::new(&cached_ls).parent().unwrap().to_path_buf();
        assert!(
            is_private_owned_dir(&cache_dir),
            "fallback dispatch cache dir must be a private 0700 directory owned by current uid"
        );
        // Replacing a symlink with a planted regular file in the fallback dir must never be trusted.
        std::fs::remove_file(&cached_ls).unwrap();
        std::fs::write(&cached_ls, "#!/bin/sh\necho planted\n").unwrap();
        let refreshed_ls = find_embedded_tool_with(
            Some(&er_no_install),
            "linux-sandbox",
            &no_env,
            Some(&fake_zel),
            None,
        )
        .expect("linux-sandbox symlink refreshed over planted regular file");
        assert_eq!(std::fs::read_link(&refreshed_ls).unwrap(), fake_zel);
        // The exit cleanup handler removes all tracked private fallback dirs.
        cleanup_self_dispatch_private_dirs();
        assert!(
            !cache_dir.exists(),
            "cleanup_self_dispatch_private_dirs must remove fallback dispatch dirs"
        );

        // `ensure_embedded_sandbox_tools_with` refreshes stale symlinks but preserves real files.
        let ib = root.join("install_base");
        std::fs::create_dir_all(&ib).unwrap();
        let old_zel = root.join("bin/old-zel");
        std::fs::write(&old_zel, "#!/bin/sh\nexit 0\n").unwrap();
        std::os::unix::fs::symlink(&old_zel, ib.join("linux-sandbox")).unwrap();
        // Place a real regular file at `process-wrapper` to verify it is never clobbered.
        std::fs::write(ib.join("process-wrapper"), "standalone-binary").unwrap();

        ensure_embedded_sandbox_tools_with(&ib, &fake_zel).unwrap();
        assert_eq!(
            std::fs::read_link(ib.join("linux-sandbox")).unwrap(),
            fake_zel
        );
        assert!(!std::fs::symlink_metadata(ib.join("process-wrapper"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_to_string(ib.join("process-wrapper")).unwrap(),
            "standalone-binary"
        );

        // When an initialized install base is available, exec_root-less lookups reuse it without
        // creating any temp fallback directory.
        let from_ib =
            find_embedded_tool_with(None, "linux-sandbox", &no_env, Some(&fake_zel), Some(&ib))
                .expect("linux-sandbox resolved from install_base hint");
        assert_eq!(PathBuf::from(&from_ib), ib.join("linux-sandbox"));
        assert!(
            SELF_DISPATCH_PRIVATE_DIRS
                .get()
                .map(|m| m.lock().unwrap().is_empty())
                .unwrap_or(true),
            "install_base hint lookup must not create a temp dispatch dir"
        );

        // Explicit env var override takes precedence over install dir and self-dispatch.
        let override_bin = root.join("custom-linux-sandbox");
        std::fs::write(&override_bin, "#!/bin/sh\nexit 0\n").unwrap();
        let override_var = format!("ZEL_TEST_OVERRIDE_LS_{}", std::process::id());
        std::env::set_var(&override_var, &override_bin);
        let resolved = find_embedded_tool_with(
            Some(&er_with_install),
            "linux-sandbox",
            &override_var,
            Some(&fake_zel),
            Some(&ib),
        );
        std::env::remove_var(&override_var);
        assert_eq!(
            resolved.as_deref(),
            Some(override_bin.to_string_lossy().as_ref())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_local_env_rewrites_tmp_temp_preserves_system_vars_and_merges_path() {
        let mut env = BTreeMap::new();
        env.insert("TMP".to_string(), "/spawn/tmp".to_string());
        env.insert("Temp".to_string(), "/spawn/temp".to_string());
        env.insert("Path".to_string(), r"C:\old".to_string());
        env.insert("PATH".to_string(), r"C:\canon".to_string());
        env.insert("KEEP".to_string(), "1".to_string());

        let mut client = BTreeMap::new();
        client.insert("Tmp".to_string(), "C:/Users/runner/Tmp".to_string());
        client.insert("TEMP".to_string(), "C:/Users/runner/Temp".to_string());
        client.insert("SYSTEMROOT".to_string(), r"C:\Windows".to_string());
        client.insert(
            "ComSpec".to_string(),
            r"C:\Windows\System32\cmd.exe".to_string(),
        );
        client.insert("PathExt".to_string(), ".COM;.EXE;.BAT;.CMD".to_string());

        let r = rewrite_windows_local_env(&env, &client, "C:/Fallback/Temp");
        assert_eq!(r["TMP"], r"C:\Users\runner\Tmp");
        assert_eq!(r["TEMP"], r"C:\Users\runner\Tmp");
        assert!(!r.contains_key("Temp"));
        assert_eq!(r["PATH"], r"C:\canon");
        assert!(!r.contains_key("Path"));
        assert_eq!(r["SystemRoot"], r"C:\Windows");
        assert_eq!(r["COMSPEC"], r"C:\Windows\System32\cmd.exe");
        assert_eq!(r["PATHEXT"], ".COM;.EXE;.BAT;.CMD");
        assert_eq!(r["KEEP"], "1");

        // When TMP is absent/empty, TEMP is used; when both are absent, fallback is used.
        client.insert("Tmp".to_string(), String::new());
        let r_temp = rewrite_windows_local_env(&BTreeMap::new(), &client, "C:/Fallback/Temp");
        assert_eq!(r_temp["TMP"], r"C:\Users\runner\Temp");
        assert_eq!(r_temp["TEMP"], r"C:\Users\runner\Temp");

        let r_fallback =
            rewrite_windows_local_env(&BTreeMap::new(), &BTreeMap::new(), "C:/Fallback/Temp");
        assert_eq!(r_fallback["TMP"], r"C:\Fallback\Temp");
        assert_eq!(r_fallback["TEMP"], r"C:\Fallback\Temp");

        // Explicit action SystemRoot is preserved without duplicating casing.
        let mut custom = BTreeMap::new();
        custom.insert("SYSTEMROOT".to_string(), r"D:\Win".to_string());
        let r_custom = rewrite_windows_local_env(&custom, &client, "C:/Fallback");
        assert_eq!(r_custom["SYSTEMROOT"], r"D:\Win");
        assert!(!r_custom.contains_key("SystemRoot"));
    }
}

#[cfg(test)]
mod windows_sandbox_tests {
    use super::*;

    #[test]
    fn windows_sandbox_command_line() {
        let b = WindowsSandboxCommandLineBuilder {
            binary: "ws.exe".into(),
            working_directory: Some("sb/execroot".into()),
            timeout: Some(Duration::from_secs(5)),
            kill_delay: Some(Duration::from_secs(2)),
            writable_paths: vec!["out".into()],
            readable_paths: vec!["in".into()],
            blocked_paths: vec!["secret".into()],
            debug: true,
        };
        assert_eq!(
            b.build(&["cmd".into(), "/c".into()]),
            [
                "ws.exe",
                "-W",
                "sb/execroot",
                "-T",
                "5",
                "-t",
                "2",
                "-w",
                "out",
                "-r",
                "in",
                "-b",
                "secret",
                "-D",
                "--",
                "cmd",
                "/c"
            ]
        );
    }

    #[test]
    fn windows_sandbox_unsupported_off_windows_or_missing_binary() {
        assert!(!windows_sandbox_supported(Path::new(
            "/definitely/missing/ws.exe"
        )));
        assert_eq!(SandboxKind::Windows.name(), "windows-sandbox");
    }
}

/// Memoizes `collect_execroot_symlink_targets` per execroot. The walk reads every directory of
/// the execroot and canonicalizes every symlink in it (hundreds of `external/<repo>` links), and
/// was repeated for each sandboxed action. The result is reused while no directory the walk
/// depended on has changed: the directories it listed and every directory traversed while
/// resolving a link (a symlink is added, removed or replaced through its directory, which bumps
/// that directory's mtime). Walks that hit an I/O error, or that depend on a directory modified
/// within the last couple of seconds (a second change could share its timestamp), are not cached.
fn cached_execroot_symlink_targets(exec_root: &Path) -> Vec<PathBuf> {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, SystemTime};
    type Entry = (BTreeMap<PathBuf, SystemTime>, Vec<PathBuf>);
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Entry>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((dirs, targets)) = cache.lock().unwrap().get(exec_root) {
        let unchanged = dirs.iter().all(|(d, m)| {
            std::fs::symlink_metadata(d)
                .and_then(|md| md.modified())
                .is_ok_and(|now| now == *m)
        });
        if unchanged {
            return targets.clone();
        }
    }
    let started = SystemTime::now();
    let mut walk = SymlinkWalk {
        complete: true,
        ..SymlinkWalk::default()
    };
    collect_execroot_symlink_targets_in(exec_root, 0, &mut walk);
    let trusted = walk.complete
        && walk.dirs.values().all(|m| {
            started
                .duration_since(*m)
                .is_ok_and(|age| age > Duration::from_secs(2))
        });
    if trusted {
        cache
            .lock()
            .unwrap()
            .insert(exec_root.to_path_buf(), (walk.dirs, walk.targets.clone()));
    }
    walk.targets
}

#[derive(Default)]
struct SymlinkWalk {
    targets: Vec<PathBuf>,
    /// Every directory the result depends on, with its mtime from before it was first read.
    dirs: BTreeMap<PathBuf, std::time::SystemTime>,
    /// False once any listing or metadata read failed (the result may be missing links).
    complete: bool,
}

impl SymlinkWalk {
    fn watch(&mut self, dir: &Path) {
        if !self.dirs.contains_key(dir) {
            match std::fs::symlink_metadata(dir).and_then(|m| m.modified()) {
                Ok(m) => {
                    self.dirs.insert(dir.to_path_buf(), m);
                }
                Err(_) => self.complete = false,
            }
        }
    }

    /// `fs::canonicalize` for an absolute path, watching the directory each component is looked
    /// up in. `None` when the path is dangling, loops or is not absolute.
    fn canonicalize(&mut self, path: &Path) -> Option<PathBuf> {
        use std::path::Component;
        if !path.is_absolute() {
            self.complete = false;
            return None;
        }
        let mut pending: Vec<std::ffi::OsString> = Vec::new();
        let push_components = |p: &Path, pending: &mut Vec<std::ffi::OsString>| {
            for c in p.components().rev() {
                pending.push(c.as_os_str().to_os_string());
            }
        };
        push_components(path, &mut pending);
        let mut cur = PathBuf::from("/");
        let mut hops = 0;
        while let Some(c) = pending.pop() {
            match Path::new(&c).components().next() {
                Some(Component::RootDir) => cur = PathBuf::from("/"),
                Some(Component::CurDir) | None => {}
                Some(Component::ParentDir) => {
                    cur.pop();
                }
                Some(Component::Normal(name)) => {
                    self.watch(&cur);
                    let next = cur.join(name);
                    let md = std::fs::symlink_metadata(&next).ok()?;
                    if md.file_type().is_symlink() {
                        hops += 1;
                        if hops > 40 {
                            return None;
                        }
                        let target = std::fs::read_link(&next).ok()?;
                        if target.is_absolute() {
                            cur = PathBuf::from("/");
                        }
                        push_components(&target, &mut pending);
                    } else {
                        cur = next;
                    }
                }
                Some(Component::Prefix(_)) => return None,
            }
        }
        Some(cur)
    }
}

/// Collects the targets (both as named and canonicalized) of symlinks found in the execroot, so
/// that those living under `/tmp` can be kept visible inside the hermetic `/tmp`. The walk does
/// not follow symlinks (so it cannot loop), has no depth bound and skips `bazel-out` (outputs hold no workspace links).
fn collect_execroot_symlink_targets_in(dir: &Path, depth: usize, walk: &mut SymlinkWalk) {
    // Record the mtime before listing, so a change made during the walk invalidates the entry.
    walk.watch(dir);
    let Ok(rd) = std::fs::read_dir(dir) else {
        walk.complete = false;
        return;
    };
    for ent in rd {
        let Ok(ent) = ent else {
            walk.complete = false;
            continue;
        };
        let Ok(ft) = ent.file_type() else {
            walk.complete = false;
            continue;
        };
        let path = ent.path();
        if ft.is_symlink() {
            if let Ok(target) = std::fs::read_link(&path) {
                let named = if target.is_absolute() {
                    target
                } else {
                    dir.join(target)
                };
                walk.targets.push(named);
            }
            if let Some(real) = walk.canonicalize(&path) {
                walk.targets.push(real);
            }
        } else if ft.is_dir() && !(depth == 0 && ent.file_name() == "bazel-out") {
            collect_execroot_symlink_targets_in(&path, depth + 1, walk);
        }
    }
}

#[cfg(all(test, unix))]
mod execroot_symlink_target_cache_tests {
    use super::*;

    #[test]
    fn cached_targets_follow_symlink_changes_in_the_execroot() {
        let root = std::env::temp_dir().join(format!("zel-exec-targets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ext = root.join("external");
        std::fs::create_dir_all(&ext).unwrap();
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::os::unix::fs::symlink(&a, ext.join("repo")).unwrap();
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap();
        assert!(cached_execroot_symlink_targets(&root).contains(&canon(&a)));
        // Wait until the directories are old enough for the cache to trust them, then repeat.
        std::thread::sleep(std::time::Duration::from_millis(2200));
        assert!(cached_execroot_symlink_targets(&root).contains(&canon(&a)));
        assert!(cached_execroot_symlink_targets(&root).contains(&canon(&a)));
        std::fs::remove_file(ext.join("repo")).unwrap();
        std::os::unix::fs::symlink(&b, ext.join("repo")).unwrap();
        let after = cached_execroot_symlink_targets(&root);
        assert!(after.contains(&canon(&b)));
        assert!(!after.contains(&canon(&a)));
        // A link in the execroot that goes through a link outside it: retargeting the outer link
        // changes the canonical target without touching any execroot directory.
        let outside = root.join("outside");
        let (c, d) = (root.join("c"), root.join("d"));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&c).unwrap();
        std::fs::create_dir_all(&d).unwrap();
        std::os::unix::fs::symlink(&c, outside.join("hop")).unwrap();
        std::os::unix::fs::symlink(outside.join("hop"), ext.join("via")).unwrap();
        // The new link is too fresh to trust; once old enough, a cached result must still follow it.
        std::thread::sleep(std::time::Duration::from_millis(2200));
        assert!(cached_execroot_symlink_targets(&root).contains(&canon(&c)));
        assert!(cached_execroot_symlink_targets(&root).contains(&canon(&c)));
        std::fs::remove_file(outside.join("hop")).unwrap();
        std::os::unix::fs::symlink(&d, outside.join("hop")).unwrap();
        let after = cached_execroot_symlink_targets(&root);
        assert!(after.contains(&canon(&d)));
        assert!(!after.contains(&canon(&c)));
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod dotted_version_error_tests {
    use super::*;

    #[test]
    fn dotted_version_messages_are_unchanged() {
        let m = |v: &str| validate_dotted_version(v).unwrap_err().to_string();
        assert_eq!(m(""), "Invalid Xcode version: empty string");
        assert_eq!(m("1..2"), "Invalid Xcode version '1..2': empty component");
        assert_eq!(
            m("1.x"),
            "Invalid Xcode version '1.x': component 'x' must start with digits"
        );
        assert_eq!(
            m("99999999999"),
            "Invalid Xcode version '99999999999': numeric overflow in '99999999999'"
        );
        assert_eq!(
            m("1.2-b"),
            "Invalid Xcode version '1.2-b': invalid suffix in '2-b'"
        );
        assert!(validate_dotted_version("11.2.1b3").is_ok());
    }
}
