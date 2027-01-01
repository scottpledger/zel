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

//! Bazel CLI Client (`zel`).
//! Mirrors `src/main/cpp/blaze.cc` (workspace discovery, `.bazelrc` loading, server lifecycle,
//! gRPC `CommandServer` connection, streaming `RunResponse`, and `ExecRequest` execution).

use std::fmt::Write as _;
pub mod bazelisk;
#[cfg(target_os = "linux")]
mod cgroup;
pub mod daemon_client;
mod platform_fs;

pub use bazelisk::{
    escape_bazelisk_source_name, plan_invocation, populate_bazelisk_cache_entry,
    resolve_version_binary, resolve_version_spec, BazeliskEnv, LauncherAction, ResolvedVersionSpec,
    VersionSource,
};

use std::io::{self, BufReader, BufWriter, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use zel_options::{discover_and_load_rc_files, split_command_line, StartupOptions};
use zel_proto::command_server::{PingRequest, PingResponse, RunRequest, RunResponse, ServerInfo};
use zel_proto::grpc_framing::{read_grpc_frame, write_grpc_frame};
use zel_server::{create_default_runtime, RpcMethod, ServerDirectories, ServerRuntime};
use zel_util::ExitCode;
use zel_vfs::{FileSystem, PathFragment};

const WORKSPACE_BOUNDARY_FILES: &[&str] = &[
    "MODULE.zel",
    "MODULE.bazel",
    "REPO.bazel",
    "WORKSPACE.zel",
    "WORKSPACE.bazel",
    "WORKSPACE",
];

/// Converts a canonicalized `Path` into a Win32/POSIX path string, turning Windows extended-length
/// drive paths (`\\?\C:\...`) into `C:\...` and extended-length UNC paths (`\\?\UNC\server\share\...`)
/// back into `\\server\share\...`.
pub fn normalize_canonical_path(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        zel_vfs::strip_windows_nt_prefix(&raw).into_owned()
    }
    #[cfg(not(windows))]
    {
        raw.into_owned()
    }
}

const BASIL_LEAF: &str = "\
                                          ,
                                       ,:' `..;
                                       `. ,;;'%
                                       +;;'%%%%%
                                        /- %,)%%
                                        `   \\ %%
                                             =  )/ \\
                                             `-'/ / \\
                                               /\\/.-.\\
                                              |  (    |
                                              |  |   ||
                                              |  |   ||
                                          _.-----'   ||
                                         / \\________,'|
                                        (((/  |       |
                                        //    |       |
                                       //     |\\      |
                                      //      | \\     |
                                     //       |  \\    |
                                    //        |   \\   |
                                   //         |    \\  |
                                  //          |    |\\ |
                                 //           |    | \\|
                                //            \\    \\
                               c'             |\\    \\
                                              | \\    \\
                                              |  \\    \\
                                              |.' \\    \\
                                             _\\    \\.-' \\
                                            (___.-(__.'\\/
";

/// Walks up from `cwd` looking for a Bazel workspace boundary marker file
/// (`WorkspaceLayout::GetWorkspace`); `None` when the client is outside any workspace.
/// Boundary markers must be regular files (or symlinks to files, not directories), and the
/// upward walk stops before `/` unless `cwd` itself is `/`.
pub fn find_workspace_root_opt(fs: &dyn FileSystem, cwd: &PathFragment) -> Option<PathFragment> {
    let cwd_is_root = cwd.path_string() == "/";
    let mut curr = Some(cwd.clone());
    while let Some(dir) = curr {
        if dir.path_string() == "/" && !cwd_is_root {
            break;
        }
        for marker in WORKSPACE_BOUNDARY_FILES {
            let candidate = dir.get_relative_str(marker);
            if fs.stat(&candidate, true).is_ok_and(|st| !st.is_directory) {
                return Some(dir);
            }
        }
        curr = dir.parent_directory();
    }
    None
}

/// Like [`find_workspace_root_opt`] but falls back to `cwd` outside a workspace.
pub fn find_workspace_root(fs: &dyn FileSystem, cwd: &PathFragment) -> PathFragment {
    find_workspace_root_opt(fs, cwd).unwrap_or_else(|| cwd.clone())
}

/// Sends a `PingRequest` to verify if an existing server is alive and matches `request_cookie`.
pub fn ping_server(address: &str, request_cookie: &str, expected_response_cookie: &str) -> bool {
    let Ok(stream) = TcpStream::connect(address) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return false,
    });
    let mut writer = BufWriter::new(stream);

    let req = PingRequest {
        cookie: request_cookie.to_string(),
    };
    let mut payload = vec![RpcMethod::Ping as u8];
    payload.extend_from_slice(&req.encode_to_vec());
    if write_grpc_frame(&mut writer, &payload).is_err() {
        return false;
    }
    let Ok(Some(resp_bytes)) = read_grpc_frame(&mut reader) else {
        return false;
    };
    let Ok(resp) = PingResponse::decode(&resp_bytes) else {
        return false;
    };
    resp.cookie == expected_response_cookie
}

/// Sends a `RunRequest` over the `CommandServer` stream and forwards `standard_output` and
/// `standard_error` chunks to the provided writers.
pub fn send_run_request<O: Write, E: Write>(
    address: &str,
    req: &RunRequest,
    expected_response_cookie: &str,
    stdout_writer: &mut O,
    stderr_writer: &mut E,
) -> io::Result<RunResponse> {
    let stream = TcpStream::connect(address)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = BufWriter::new(stream);

    let mut frame = vec![RpcMethod::Run as u8];
    frame.extend_from_slice(&req.encode_to_vec());
    write_grpc_frame(&mut writer, &frame)?;

    let mut final_response = RunResponse {
        exit_code: ExitCode::BLAZE_INTERNAL_ERROR.numeric_exit_code(),
        finished: true,
        ..Default::default()
    };

    while let Some(resp_bytes) = read_grpc_frame(&mut reader)? {
        let resp = RunResponse::decode(&resp_bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        if !expected_response_cookie.is_empty() && resp.cookie != expected_response_cookie {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Server response cookie mismatch",
            ));
        }
        if !resp.standard_output.is_empty() {
            stdout_writer.write_all(&resp.standard_output)?;
            stdout_writer.flush()?;
        }
        if !resp.standard_error.is_empty() {
            stderr_writer.write_all(&resp.standard_error)?;
            stderr_writer.flush()?;
        }
        if resp.finished {
            final_response = resp;
            break;
        }
    }

    Ok(final_response)
}

/// Reads `$OUTPUT_BASE/server/server_info.rawproto` if present.
pub fn read_existing_server_info(
    fs: &dyn FileSystem,
    output_base: &PathFragment,
) -> Option<ServerInfo> {
    let info_path = output_base
        .get_relative_str("server")
        .get_relative_str("server_info.rawproto");
    let bytes = fs.read_file(&info_path).ok()?;
    ServerInfo::decode(&bytes).ok()
}

/// Reads `$OUTPUT_BASE/server/build_label.txt` if present.
pub fn read_existing_server_build_label(
    fs: &dyn FileSystem,
    output_base: &PathFragment,
) -> Option<String> {
    let label_path = output_base
        .get_relative_str("server")
        .get_relative_str("build_label.txt");
    let bytes = fs.read_file(&label_path).ok()?;
    let label = String::from_utf8_lossy(&bytes).trim().to_string();
    if label.is_empty() {
        None
    } else {
        Some(label)
    }
}

/// Entrypoint for running a CLI invocation and returning the numeric exit code.
pub fn execute_cli<O: Write + Send, E: Write + Send>(
    raw_args: &[String],
    cwd: &PathFragment,
    fs: Arc<dyn FileSystem>,
    stdout_writer: &mut O,
    stderr_writer: &mut E,
) -> i32 {
    let proc_env = BazeliskEnv::from_process_env();
    let is_host_fs = proc_env
        .current_exe
        .as_ref()
        .is_some_and(|exe| fs.exists(exe, true));
    let env = if is_host_fs {
        proc_env
    } else {
        BazeliskEnv::default()
    };
    let mut exec_request = None;
    execute_cli_with_exec(
        raw_args,
        cwd,
        fs,
        &env,
        stdout_writer,
        stderr_writer,
        &mut exec_request,
    )
}

/// Entrypoint for running a CLI invocation with an explicit `BazeliskEnv` configuration.
pub fn execute_cli_with_env<O: Write + Send, E: Write + Send>(
    raw_args: &[String],
    cwd: &PathFragment,
    fs: Arc<dyn FileSystem>,
    env: &BazeliskEnv,
    stdout_writer: &mut O,
    stderr_writer: &mut E,
) -> i32 {
    let mut exec_request = None;
    execute_cli_with_exec(
        raw_args,
        cwd,
        fs,
        env,
        stdout_writer,
        stderr_writer,
        &mut exec_request,
    )
}

/// Directories the client substitutes for `PathToReplace` placeholders in an `ExecRequest`.
#[derive(Debug, Clone, Default)]
pub struct ExecPathContext {
    pub output_base: String,
    pub workspace_dir: String,
    pub working_dir: String,
}

/// An `ExecRequest` together with the directories needed to apply it.
#[derive(Debug, Clone)]
pub struct PendingExec {
    pub request: zel_proto::command_server::ExecRequest,
    pub paths: ExecPathContext,
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Applies a server `ExecRequest` exactly like the Bazel client: writes `--script_path` scripts
/// (and returns 0 without running), otherwise substitutes `PathToReplace` placeholders, sets up
/// the environment, `chdir`s and `exec`s the command (never returns on success on Unix).
/// Returns an exit code only if the program could not be exec'd or a script was written.
pub fn perform_exec_request(pending: &PendingExec) -> i32 {
    use zel_proto::command_server::PathToReplaceType;
    let req = &pending.request;
    let replace = |s: &[u8]| -> String {
        let mut out = lossy(s);
        for p in &req.path_to_replace {
            let actual = match p.r#type {
                PathToReplaceType::OutputBase => &pending.paths.output_base,
                PathToReplaceType::BuildWorkingDirectory => &pending.paths.working_dir,
                PathToReplaceType::BuildWorkspaceDirectory => &pending.paths.workspace_dir,
                _ => continue,
            };
            let ph = lossy(&p.value);
            if !ph.is_empty() {
                out = out.replace(&ph, actual);
            }
        }
        out
    };
    if let Some(sp) = &req.script_path {
        let path = lossy(&sp.script_path);
        // `blaze_util::WriteFile(..., 0755)`: unlink any existing file, symlink, or Windows
        // directory junction/reparse point first so links are replaced rather than followed.
        zel_vfs::unlink_path_for_write(std::path::Path::new(&path));
        let write_res = {
            let mut oo = std::fs::OpenOptions::new();
            oo.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                oo.mode(0o755);
            }
            oo.open(&path)
                .and_then(|mut f| f.write_all(&sp.script_contents))
        };
        if let Err(e) = write_res {
            eprintln!("ERROR: Could not write script '{path}': {e}");
            return ExitCode::LOCAL_ENVIRONMENTAL_ERROR.numeric_exit_code();
        }
        return 0;
    }
    if !req.should_exec {
        return 0;
    }
    if req.argv.is_empty() {
        eprintln!("ERROR: empty exec request");
        return ExitCode::BLAZE_INTERNAL_ERROR.numeric_exit_code();
    }
    let argv: Vec<String> = req.argv.iter().map(|a| replace(a)).collect();
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    for name in &req.environment_variable_to_clear {
        cmd.env_remove(lossy(name));
    }
    for ev in &req.environment_variable {
        cmd.env(lossy(&ev.name), replace(&ev.value));
    }
    if !req.working_directory.is_empty() {
        cmd.current_dir(replace(&req.working_directory));
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        eprintln!("ERROR: Cannot execute {}: {}", argv[0], err);
        ExitCode::LOCAL_ENVIRONMENTAL_ERROR.numeric_exit_code()
    }
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!("ERROR: Cannot execute {}: {}", argv[0], e);
            ExitCode::LOCAL_ENVIRONMENTAL_ERROR.numeric_exit_code()
        }
    }
}

#[cfg(unix)]
extern "C" {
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

fn client_timestamp() -> String {
    let now = std::time::SystemTime::now();
    let since = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = since.as_secs();
    let millis = since.subsec_millis();
    #[cfg(unix)]
    unsafe {
        let t = secs as i64;
        let mut tm: Tm = std::mem::zeroed();
        if !localtime_r(&t, &mut tm).is_null() {
            return format!(
                "{:02}:{:02}:{:02}.{:03}",
                tm.tm_hour, tm.tm_min, tm.tm_sec, millis
            );
        }
    }
    let s = secs % 60;
    let mi = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    format!("{h:02}:{mi:02}:{s:02}.{millis:03}")
}

fn fatal_blaze_error(msg: &str) -> String {
    let clean = if let Some(idx) = msg.find(" :: ") {
        &msg[idx + 4..]
    } else {
        msg.strip_prefix("ERROR: ").unwrap_or(msg)
    };
    format!(
        "[FATAL {} src/main/cpp/blaze.cc:1275] {}",
        client_timestamp(),
        clean
    )
}

/// `OptionProcessor::PrintStartupOptionsProvenanceMessage` /
/// `BlazeCommandDispatcher`'s "Reading 'startup' options from <rc>: a, b" notes: one per run of
/// consecutive startup options with the same rc source (command-line ones, whose source is empty
/// in blaze.cc, are skipped).
fn startup_provenance_lines(startup: &StartupOptions, sep: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut last_rc = String::new();
    let mut accumulated: Vec<String> = Vec::new();
    for o in &startup.raw_tagged_options {
        let src = String::from_utf8_lossy(&o.source).to_string();
        if src.is_empty() || src == "command line" {
            continue;
        }
        if !last_rc.is_empty() && src != last_rc {
            lines.push(format!(
                "INFO: Reading 'startup' options from {last_rc}: {}",
                accumulated.join(sep)
            ));
            accumulated.clear();
        }
        last_rc = src;
        accumulated.push(String::from_utf8_lossy(&o.option).to_string());
    }
    if !last_rc.is_empty() {
        lines.push(format!(
            "INFO: Reading 'startup' options from {last_rc}: {}",
            accumulated.join(sep)
        ));
    }
    lines
}

/// A fatal client error after rc discovery started (`ParseOptionsOrDie`): the startup option
/// provenance goes to stderr first, then the buffered `BAZEL_LOG(INFO)` lines, then the FATAL line.
fn fatal_after_rc_parsing(startup: &StartupOptions, msg: &str) -> String {
    let mut out = String::new();
    for l in startup_provenance_lines(startup, " ") {
        out.push_str(&l);
        out.push('\n');
    }
    for (loc, m) in zel_options::rc::take_client_log() {
        let _ = writeln!(out, "[INFO {} {loc}] {m}", client_timestamp());
    }
    out.push_str(&fatal_blaze_error(msg));
    out
}

#[allow(dead_code)]
fn error_option_processor(msg: &str) -> String {
    format!(
        "[ERROR {} src/main/cpp/option_processor.cc:362] {}",
        client_timestamp(),
        msg
    )
}

/// Resolves the client's home directory (`GetHomeDir` in `blaze_util_posix.cc` / `blaze_util_windows.cc`).
pub fn client_home_dir() -> Option<String> {
    if let Ok(h) = std::env::var("HOME") {
        if !h.is_empty() {
            return Some(h);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(up) = std::env::var("USERPROFILE") {
            if !up.is_empty() {
                return Some(up);
            }
        }
    }
    zel_server::sys::passwd_home_dir()
}

/// Resolves the client's username (`GetUserName` in `blaze_util_posix.cc` / `blaze_util_windows.cc`).
pub fn client_user_name() -> String {
    if let Ok(u) = std::env::var("USER") {
        if !u.is_empty() {
            return u;
        }
    }
    if let Ok(u) = std::env::var("USERNAME") {
        if !u.is_empty() {
            return u;
        }
    }
    if let Some(u) = zel_server::sys::passwd_user_name() {
        return u;
    }
    "bazel".to_string()
}

/// Normalizes a client environment key matching `OptionProcessor::PreprocessEnvString`
/// (`option_processor_windows.cc` uppercases well-known Windows system keys).
pub fn normalize_client_env_key(key: &str) -> String {
    if cfg!(windows) {
        for special in [
            "PATH",
            "SYSTEMROOT",
            "SYSTEMDRIVE",
            "TEMP",
            "TEMPDIR",
            "TMP",
        ] {
            if key.eq_ignore_ascii_case(special) {
                return special.to_string();
            }
        }
    }
    key.to_string()
}

/// Whether an environment variable name can be forwarded as `--client_env=NAME=VALUE`.
///
/// `cmd.exe` keeps hidden per-drive working-directory entries such as `=C:` and `=ExitCode` in the
/// process environment. Their names start with `=`, so `--client_env==C:=C:\\dir` cannot be
/// parsed as `name=value` and the server rejects the whole command line. They are not meaningful
/// to actions, so they are dropped (as are empty names).
pub fn is_forwardable_env_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('=')
}

/// Returns the client's processed environment (`OptionProcessor::GetProcessedEnv`).
pub fn processed_client_env() -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    for (k, v) in std::env::vars_os() {
        let (Ok(ks), Ok(vs)) = (k.into_string(), v.into_string()) else {
            continue;
        };
        if !is_forwardable_env_name(&ks) {
            continue;
        }
        let norm_k = normalize_client_env_key(&ks);
        env.push((norm_k, vs));
    }
    let (darwin_tmp, darwin_cache) = zel_server::sys::darwin_user_dirs();
    if let Some(tmp) = darwin_tmp {
        if !env.iter().any(|(k, _)| k == "DARWIN_USER_TEMP_DIR") {
            env.push(("DARWIN_USER_TEMP_DIR".to_string(), tmp));
        }
    }
    if let Some(cache) = darwin_cache {
        if !env.iter().any(|(k, _)| k == "DARWIN_USER_CACHE_DIR") {
            env.push(("DARWIN_USER_CACHE_DIR".to_string(), cache));
        }
    }
    env
}

#[cfg(windows)]
fn detect_bash_and_export_bazel_sh() {
    if std::env::var_os("BAZEL_SH").is_some_and(|v| !v.is_empty()) {
        return;
    }
    if let Some(path_os) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_os) {
            let cand = dir.join("bash.exe");
            if cand.is_file() {
                std::env::set_var("BAZEL_SH", &cand);
                return;
            }
        }
    }
    for cand in [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
        r"C:\msys64\usr\bin\bash.exe",
    ] {
        if std::path::Path::new(cand).is_file() {
            std::env::set_var("BAZEL_SH", cand);
            return;
        }
    }
}

/// Resolves the exit code when the server disconnects abruptly during `Run`:
/// checks `<output_base>/blaze_oomed` (exit 33) and `<output_base>/exit_code_to_use_on_abrupt_exit`,
/// defaulting to `BLAZE_INTERNAL_ERROR` (37).
pub fn resolve_abrupt_exit_code<E: Write>(
    output_base: &std::path::Path,
    jvm_out: &std::path::Path,
    status_code: i32,
    status_message: &str,
    stderr_writer: &mut E,
) -> i32 {
    for oom_marker in [
        output_base.join("blaze_oomed"),
        output_base.join("server/blaze_oomed"),
    ] {
        if oom_marker.exists() {
            let _ = std::fs::remove_file(&oom_marker);
            let _ = writeln!(
                stderr_writer,
                "Server terminated abruptly (error code: {status_code}, error message: '{status_message}', log file: '{}')\n\
                 ERROR: The Bazel server ran out of memory and crashed.",
                jvm_out.display()
            );
            return ExitCode::OOM_ERROR.numeric_exit_code();
        }
    }
    let custom_exit_file = output_base.join("exit_code_to_use_on_abrupt_exit");
    if let Ok(raw) = std::fs::read_to_string(&custom_exit_file) {
        let _ = std::fs::remove_file(&custom_exit_file);
        if let Ok(custom_code) = raw.trim().parse::<i32>() {
            let _ = writeln!(
                stderr_writer,
                "Server terminated abruptly (error code: {status_code}, error message: '{status_message}', log file: '{}')\n",
                jvm_out.display()
            );
            return custom_code;
        }
    }
    let _ = writeln!(
        stderr_writer,
        "Server terminated abruptly (error code: {status_code}, error message: '{}', log file: '{}')\n",
        status_message,
        jvm_out.display()
    );
    ExitCode::BLAZE_INTERNAL_ERROR.numeric_exit_code()
}

/// Like [`execute_cli`] but surfaces a server `ExecRequest` (as used by `run`) to the caller.
pub fn execute_cli_with_exec<O: Write + Send, E: Write + Send>(
    raw_args: &[String],
    cwd: &PathFragment,
    fs: Arc<dyn FileSystem>,
    env: &BazeliskEnv,
    stdout_writer: &mut O,
    stderr_writer: &mut E,
    exec_request: &mut Option<PendingExec>,
) -> i32 {
    let client_start = std::time::Instant::now();
    // Internal flag used when spawning the background server process
    if raw_args.first().map(std::string::String::as_str) == Some("--internal_server_daemon") {
        return run_background_daemon(&raw_args[1..]);
    }

    // `blaze.cc` `Main`: bare `bazel leaf` easter egg exits immediately before workspace/rc setup.
    if raw_args.len() == 1 && raw_args[0] == "leaf" {
        let _ = write!(stdout_writer, "{BASIL_LEAF}");
        return ExitCode::SUCCESS.numeric_exit_code();
    }

    #[cfg(windows)]
    detect_bash_and_export_bazel_sh();

    // Built-in Bazelisk behavior: version resolution (`USE_BAZEL_VERSION`, `.bazelversion`),
    // enforcement and `tools/bazel` wrapper delegation. Only against the host file system.
    let ws = find_workspace_root(fs.as_ref(), cwd);
    match bazelisk::plan_invocation(fs.as_ref(), cwd, &ws, raw_args, env) {
        Ok(LauncherAction::RunInProcess { spec }) => {
            if let Some(ref warn) = spec.warn_message {
                let _ = writeln!(stderr_writer, "{warn}");
            }
        }
        Ok(LauncherAction::ExecExternal {
            program,
            args,
            env_vars,
            spec,
        }) => {
            if let Some(ref warn) = spec.warn_message {
                let _ = writeln!(stderr_writer, "{warn}");
            }
            return match bazelisk::execute_external_action(
                &program,
                &args,
                &env_vars,
                cwd,
                env.inherit_stdio,
                stdout_writer,
                stderr_writer,
            ) {
                Ok(code) => code,
                Err(e) => {
                    let _ = writeln!(stderr_writer, "ERROR: {e}");
                    ExitCode::LOCAL_ENVIRONMENTAL_ERROR.numeric_exit_code()
                }
            };
        }
        Err(e) => {
            let _ = writeln!(stderr_writer, "ERROR: {e}");
            return ExitCode::LOCAL_ENVIRONMENTAL_ERROR.numeric_exit_code();
        }
    }

    let (mut startup, command, raw_cmd_args) = match split_command_line(raw_args) {
        Ok(res) => res,
        Err(e) => {
            let _ = writeln!(
                stderr_writer,
                "{}",
                fatal_blaze_error(&e.format_bazel_error())
            );
            return ExitCode::COMMAND_LINE_ERROR.numeric_exit_code();
        }
    };

    // Fast path for `zel --version` / `bazel --version` (does not start server or load rc files)
    if command == "version" && raw_cmd_args.iter().any(|a| a == "--startup_version") {
        let prefix = zel_server::version_product_prefix();
        let _ = writeln!(stdout_writer, "{prefix} {}", env.current_version);
        return ExitCode::SUCCESS.numeric_exit_code();
    }

    // Outside a workspace the workspace is empty (output base = md5(""), like blaze.cc).
    let workspace_found = find_workspace_root_opt(fs.as_ref(), cwd);
    let workspace_dir = workspace_found
        .clone()
        .unwrap_or_else(|| PathFragment::create(""));

    let home = client_home_dir();
    let user = client_user_name();

    // Discover and load rc files in exact Bazel precedence order
    let rc_config = match discover_and_load_rc_files(
        &mut startup,
        workspace_found.as_ref(),
        home.as_deref(),
        cwd,
        fs.as_ref(),
        &zel_util::default_bazel_version(),
    ) {
        Ok(cfg) => cfg,
        Err(e) => {
            // `ParseErrorToExitCode`: unreadable rc files are INTERNAL_ERROR, everything else BAD_ARGV.
            let code = if e
                .message
                .starts_with("Unexpected error reading config file")
            {
                ExitCode::BLAZE_INTERNAL_ERROR
            } else {
                ExitCode::COMMAND_LINE_ERROR
            };
            let msg = e
                .message
                .strip_prefix("FATAL: ")
                .unwrap_or(&e.message)
                .to_string();
            let _ = writeln!(stderr_writer, "{}", fatal_after_rc_parsing(&startup, &msg));
            return code.numeric_exit_code();
        }
    };
    if let Some(e) = startup.deferred_error.take() {
        let _ = writeln!(
            stderr_writer,
            "{}",
            fatal_after_rc_parsing(&startup, &e.message)
        );
        return ExitCode::COMMAND_LINE_ERROR.numeric_exit_code();
    }
    for warn in &rc_config.warnings {
        let _ = writeln!(stderr_writer, "{warn}");
    }

    if !startup.workspace_rc {
        if let Some(ref ws) = workspace_found {
            let rc_file = ws.get_relative_str(".bazelrc");
            if fs.exists(&rc_file, false) {
                let real_rc = std::fs::canonicalize(rc_file.path_string())
                    .map(|p| std::path::PathBuf::from(normalize_canonical_path(&p)))
                    .unwrap_or_else(|_| std::path::PathBuf::from(rc_file.path_string()));
                let _ = writeln!(
                    stderr_writer,
                    "WARNING: The following rc files are no longer being read, please transfer their contents or import their path into one of the standard rc files:\n{}",
                    real_rc.display()
                );
            }
        }
    }

    // Bare `zel` without workspace: Bazel prints error that it must be invoked from within a workspace
    if command.is_empty() && workspace_found.is_none() {
        let prefix = if startup.product_name == "bazel" || startup.product_name.is_empty() {
            "Bazel"
        } else {
            &startup.product_name
        };
        let _ = writeln!(
            stderr_writer,
            "ERROR: {prefix} must be invoked from within a workspace (below a directory having a MODULE.bazel file).\nSee documentation at https://bazel.build/concepts/build-ref#workspace"
        );
        return ExitCode::COMMAND_LINE_ERROR.numeric_exit_code();
    }

    let effective_cmd = if command.is_empty() {
        "help".to_string()
    } else {
        command
    };

    if workspace_found.is_none() {
        // Outside a workspace, Bazel forces batch mode (`blaze.cc`) so non-workspace commands
        // (`version`, `help`, `canonicalize-flags`, ...) never spawn an idle daemon on `md5("")`.
        startup.batch = true;
        if let Some(spec) = zel_server::commands::command_spec(&effective_cmd) {
            if spec.must_run_in_workspace {
                let prefix = if startup.product_name == "bazel" || startup.product_name.is_empty() {
                    "Bazel"
                } else {
                    &startup.product_name
                };
                let _ = writeln!(
                    stderr_writer,
                    "ERROR: {prefix} '{effective_cmd}' must be invoked from within a workspace (below a directory having a MODULE.bazel file).\nSee documentation at https://bazel.build/concepts/build-ref#workspace"
                );
                return ExitCode::COMMAND_LINE_ERROR.numeric_exit_code();
            }
        }
    }

    // rc options are structured for the invoked command itself (BlazeOptionHandler), also for
    // `canonicalize-flags` (whose `--for_command` only affects how the command line is parsed).
    let rc_command = effective_cmd.as_str();

    let (expanded_cmd_args, rc_diagnostics) =
        match rc_config.expand_command_args_with_diagnostics(rc_command, &raw_cmd_args) {
            Ok(res) => res,
            Err(e) => {
                let _ = writeln!(stderr_writer, "ERROR: {e}");
                return ExitCode::COMMAND_LINE_ERROR.numeric_exit_code();
            }
        };
    let output_user_root = startup.resolve_output_user_root(&user, home.as_deref());
    let raw_output_base = startup.resolve_output_base(&workspace_dir, &user, home.as_deref());
    let install_md5 = binary_install_md5();
    let install_base = startup.resolve_install_base(&install_md5, &user, home.as_deref());

    // `StartupOptions::SanityCheckJavabase` (`--server_javabase`), then `PrepareDirectories`
    // (`output_user_root`, `output_base`), as the C++ client does before it talks to a server.
    if let Some(desc) = startup.parsed_options.get("server_javabase") {
        let jb_raw = desc.raw_values.last().cloned().unwrap_or_default();
        let jb = startup
            .server_javabase
            .as_ref()
            .map(|p| p.path_string().to_string())
            .unwrap_or_else(|| jb_raw.clone());
        if !jb_raw.is_empty() && !jb.is_empty() {
            let java = std::path::Path::new(&jb).join(if cfg!(windows) {
                "bin/java.exe"
            } else {
                "bin/java"
            });
            let problem = match std::fs::metadata(&java) {
                Err(_) => Some(format!("Couldn't find java at '{}'.", java.display())),
                Ok(m) => {
                    #[cfg(unix)]
                    let non_exec = {
                        use std::os::unix::fs::PermissionsExt;
                        m.is_dir() || m.permissions().mode() & 0o111 == 0
                    };
                    #[cfg(not(unix))]
                    let non_exec = m.is_dir();
                    if non_exec {
                        Some(format!(
                            "Java at '{}' exists but is not executable: {}",
                            java.display(),
                            daemon_client::errno_string(&std::io::Error::from_raw_os_error(13))
                        ))
                    } else {
                        None
                    }
                }
            };
            if let Some(p) = problem {
                let src = if desc.source.is_empty() || desc.source == "command line" {
                    "on the command line".to_string()
                } else {
                    format!("in {}", desc.source)
                };
                let _ = writeln!(stderr_writer, "ERROR: {p}");
                let _ = writeln!(
                    stderr_writer,
                    "ERROR:   The java path was specified by a '--server_javabase' option {src}"
                );
                return ExitCode::COMMAND_LINE_ERROR.numeric_exit_code();
            }
        }
    }
    if let Err(code) = daemon_client::prepare_directories(
        std::path::Path::new(output_user_root.path_string()),
        std::path::Path::new(raw_output_base.path_string()),
        stderr_writer,
    ) {
        return code;
    }
    // `blaze_util::MakeCanonical(output_base.c_str())` after `PrepareDirectories`.
    let output_base = std::fs::canonicalize(raw_output_base.path_string())
        .map(|c| PathFragment::create(&normalize_canonical_path(&c)))
        .unwrap_or(raw_output_base);

    // `RepositoryOptions`/`BazelRepositoryModule`: the default repo contents cache
    // (`<output_user_root>/cache/repos/v1/contents`) must not live inside the main repository.
    if !workspace_dir.path_string().is_empty()
        && !expanded_cmd_args
            .iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| a == "--repo_contents_cache" || a.starts_with("--repo_contents_cache="))
        && !matches!(
            effective_cmd.as_str(),
            "help" | "version" | "shutdown" | "clean"
        )
    {
        let real = |p: &str| {
            std::fs::canonicalize(p)
                .map(|c| {
                    PathFragment::create(&normalize_canonical_path(&c))
                        .path_string()
                        .to_string()
                })
                .unwrap_or_else(|_| p.to_string())
        };
        let cache = format!(
            "{}/cache/repos/v1/contents",
            real(output_user_root.path_string())
        );
        let ws = real(workspace_dir.path_string());
        if cache.starts_with(&format!("{}/", ws.trim_end_matches('/'))) {
            let _ = writeln!(
                stderr_writer,
                "ERROR: The repo contents cache [{cache}] is inside the main repo [{ws}]. This can cause spurious failures. Disable the repo contents cache with `--repo_contents_cache=`, or specify `--repo_contents_cache=<path outside the main repo>`."
            );
            return ExitCode::COMMAND_LINE_ERROR.numeric_exit_code();
        }
    }

    // `shutdown` without a live server returns in the client before any option provenance is printed.
    let shutdown_without_server = effective_cmd == "shutdown"
        && daemon_client::find_running_server(
            &std::path::Path::new(output_base.path_string()).join("server"),
        )
        .is_none();
    // `--announce_rc` is an option of the invoked command: arguments after a `--` terminator are residue
    // (e.g. the flags `canonicalize-flags` is asked to canonicalize) and never set it.
    // The effective value comes from the command's own option parser (last occurrence wins,
    // all boolean spellings, option arguments are not mistaken for flags).
    let announce_rc = !shutdown_without_server && {
        let tokens: Vec<String> = expanded_cmd_args
            .iter()
            .take_while(|a| a.as_str() != "--")
            .cloned()
            .collect();
        match zel_options::ParsedCommandOptions::parse_for_command(&effective_cmd, &tokens) {
            Ok(parsed) => parsed.get_bool("announce_rc").unwrap_or(false),
            // Unparseable here (e.g. an unknown option the server reports later): fall back to
            // a last-wins scan of the boolean spellings.
            Err(_) => tokens.iter().fold(false, |cur, a| match a.as_str() {
                "--announce_rc" | "--announce_rc=true" | "--announce_rc=yes"
                | "--announce_rc=1" => true,
                "--noannounce_rc"
                | "--announce_rc=false"
                | "--announce_rc=no"
                | "--announce_rc=0" => false,
                _ => cur,
            }),
        }
    };
    let is_emacs = std::env::var("EMACS").ok().as_deref() == Some("t")
        || std::env::var_os("INSIDE_EMACS").is_some();
    if announce_rc {
        for l in startup_provenance_lines(&startup, " ") {
            let _ = writeln!(stderr_writer, "{l}");
        }
        // The launcher's own `common` chunk (blaze.cc passes --isatty/--terminal_columns/[--emacs]
        // through `--default_override=0:common=...`, source "client").
        let emacs_suffix = if is_emacs { " --emacs" } else { "" };
        let _ = writeln!(
            stderr_writer,
            "INFO: Options provided by the client:\n  Inherited 'common' options: --isatty={} --terminal_columns={}{emacs_suffix}",
            if zel_server::sys::is_standard_terminal() { 1 } else { 0 },
            zel_server::sys::terminal_columns(2)
        );
        for diag in &rc_diagnostics {
            let _ = writeln!(stderr_writer, "{diag}");
        }
    }

    if effective_cmd == "exec-server" && startup.batch {
        let _ = writeln!(
            stderr_writer,
            "FATAL: exec-server command is not compatible with --batch"
        );
        return ExitCode::COMMAND_LINE_ERROR.numeric_exit_code();
    }

    // Acquire install-base and output-base locks (`blaze.cc` `RunLauncher` -> `AcquireLocks`),
    // recording total wait time for `--command_wait_time`.
    let exe_path = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            let _ = writeln!(stderr_writer, "ERROR: cannot determine own path: {e}");
            return ExitCode::LOCAL_ENVIRONMENTAL_ERROR.numeric_exit_code();
        }
    };
    let (install_lock, install_wait_ms) = if startup_flag(&startup, "lock_install_base", true) {
        match daemon_client::acquire_install_base_lock(
            install_base.path_string(),
            startup.batch,
            stderr_writer,
        ) {
            Ok(v) => v,
            Err(code) => return code,
        }
    } else {
        (None, 0)
    };
    // Mark the install base as recently used so idle servers of other installs do not
    // garbage-collect it (`InstallBaseGarbageCollector`). Best effort.
    if let Ok(dir) = std::fs::File::open(install_base.path_string()) {
        let _ = dir.set_modified(std::time::SystemTime::now());
    }
    let (output_lock, output_wait_ms) = match daemon_client::acquire_output_base_lock(
        std::path::Path::new(output_base.path_string()),
        startup.batch,
        startup.block_for_lock,
        stderr_writer,
    ) {
        Ok(v) => v,
        Err(code) => return code,
    };
    // `WarnFilesystemType` runs once the locks are held, before the server is contacted.
    platform_fs::warn_filesystem_type(
        std::path::Path::new(output_base.path_string()),
        stderr_writer,
    );
    let wait_ms = install_wait_ms + output_wait_ms;
    let client_locks = daemon_client::ClientLocks {
        install_lock,
        output_lock,
    };

    if effective_cmd == "exec-server" {
        let spec = daemon_client::ServerSpec {
            exe: exe_path,
            startup: &startup,
            workspace_dir: workspace_dir.path_string(),
            output_base: output_base.path_string(),
            install_base: install_base.path_string(),
            output_user_root: output_user_root.path_string(),
            install_md5: &install_md5,
        };
        let server_dir = spec.server_dir();
        if let Some(existing) =
            daemon_client::find_running_server_with_timeout(&server_dir, spec.connect_timeout())
        {
            let _ = writeln!(
                stderr_writer,
                "FATAL: exec-server failed, please shut down existing server pid={} and retry.",
                existing.info.pid
            );
            return ExitCode::LOCAL_ENVIRONMENTAL_ERROR.numeric_exit_code();
        }
        let mut none_srv = None;
        if let Err((code, msg)) =
            daemon_client::ensure_correct_running_version(&spec, &mut none_srv)
        {
            let _ = writeln!(stderr_writer, "FATAL: {msg}");
            return code;
        }
        let _ = std::fs::create_dir_all(&server_dir);
        let _ = std::fs::write(
            server_dir.join("server.pid.txt"),
            format!("{}\n", std::process::id()),
        );
        let server_args = spec.server_args();
        let _ = std::fs::write(server_dir.join("cmdline"), server_args.join("\0"));
        if !workspace_dir.path_string().is_empty() {
            let _ = std::env::set_current_dir(workspace_dir.path_string());
        }
        drop(client_locks);
        return run_background_daemon(&server_args);
    }

    let startup_ms = client_start.elapsed().as_millis() as u64;
    let mut full_argv_bytes = Vec::with_capacity(12 + expanded_cmd_args.len());
    full_argv_bytes.push(effective_cmd.as_bytes().to_vec());
    full_argv_bytes.push(format!("--startup_time={startup_ms}").into_bytes());
    full_argv_bytes.push(format!("--command_wait_time={wait_ms}").into_bytes());
    full_argv_bytes.push(b"--extract_data_time=0".to_vec());
    full_argv_bytes.push(format!("--binary_path={}", exe_path.display()).into_bytes());
    full_argv_bytes.push(format!("--client_cwd={}", cwd.path_string()).into_bytes());
    if !matches!(effective_cmd.as_str(), "help" | "version" | "shutdown") {
        for (k, v) in processed_client_env() {
            full_argv_bytes.push(format!("--client_env={k}={v}").into_bytes());
        }
    }
    let tty = zel_server::sys::is_standard_terminal();
    full_argv_bytes.push(format!("--isatty={}", if tty { 1 } else { 0 }).into_bytes());
    full_argv_bytes.push(
        format!(
            "--terminal_columns={}",
            zel_server::sys::terminal_columns(2)
        )
        .into_bytes(),
    );
    if is_emacs {
        full_argv_bytes.push(b"--emacs".to_vec());
    }
    for a in &expanded_cmd_args {
        full_argv_bytes.push(a.as_bytes().to_vec());
    }

    let run_req = RunRequest {
        cookie: "batch-cookie".to_string(),
        arg: full_argv_bytes,
        block_for_lock: startup.block_for_lock,
        client_description: format!("pid={}", std::process::id()),
        invocation_policy: startup.invocation_policy.clone(),
        startup_options: startup.raw_tagged_options.clone(),
        preemptible: startup_flag(&startup, "preemptible", false),
        command_extensions: Vec::new(),
        quiet: startup.quiet,
    };

    if effective_cmd == "shutdown" {
        let in_ws = find_workspace_root_opt(fs.as_ref(), cwd).is_some();
        if !in_ws {
            let prod = if startup.product_name.is_empty() {
                "Bazel"
            } else {
                &startup.product_name
            };
            let _ = writeln!(
                stderr_writer,
                "WARNING: Running command \"shutdown\" in batch mode.  Batch mode is triggered\n\
                 when not running {prod} within a workspace. If you intend to shutdown an\n\
                 existing {prod} server, run \"{} shutdown\" from the directory where\n\
                 it was started.",
                prod.to_ascii_lowercase()
            );
        }
        // `blaze.cc`: with no live server the client returns before the command is ever parsed (exit 0, no
        // message about unrecognized arguments); otherwise the *server* parses the options.
        let server_dir = std::path::Path::new(output_base.path_string()).join("server");
        if daemon_client::find_running_server(&server_dir).is_none() {
            return 0;
        }
        let parsed = match zel_options::ParsedCommandOptions::parse_for_command(
            "shutdown",
            &expanded_cmd_args,
        ) {
            Ok(p) => p,
            Err(e) => {
                let _ = writeln!(stderr_writer, "{}", e.format_bazel_error());
                return ExitCode::COMMAND_LINE_ERROR.numeric_exit_code();
            }
        };
        if !parsed.targets.is_empty() {
            let _ = writeln!(
                stderr_writer,
                "ERROR: Unrecognized arguments: {}",
                parsed.targets.join(" ")
            );
            return ExitCode::COMMAND_LINE_ERROR.numeric_exit_code();
        }
    }

    // Persistent server mode (default): find / (re)start the daemon, stream the command, release locks when Run RPC starts.
    if !startup.batch && std::path::Path::new(cwd.path_string()).is_dir() {
        let paths = ExecPathContext {
            output_base: output_base.path_string().to_string(),
            workspace_dir: workspace_dir.path_string().to_string(),
            working_dir: cwd.path_string().to_string(),
        };
        return run_with_daemon(
            &startup,
            exe_path,
            run_req,
            paths,
            output_user_root.path_string(),
            client_locks,
            stdout_writer,
            stderr_writer,
            exec_request,
        );
    }

    // Fallback / `--batch` mode execution (`RunBatchMode`: kill any running server on this output_base,
    // keep locks held for the duration of the command).
    let spec = daemon_client::ServerSpec {
        exe: exe_path,
        startup: &startup,
        workspace_dir: workspace_dir.path_string(),
        output_base: output_base.path_string(),
        install_base: install_base.path_string(),
        output_user_root: output_user_root.path_string(),
        install_md5: &install_md5,
    };
    let server_dir = spec.server_dir();
    if let Some(existing) =
        daemon_client::find_running_server_with_timeout(&server_dir, spec.connect_timeout())
    {
        daemon_client::kill_running_server(
            Some(&existing),
            &server_dir,
            startup.block_for_lock,
            spec.connect_timeout(),
        );
    }
    let mut none_srv = None;
    let _ = daemon_client::ensure_correct_running_version(&spec, &mut none_srv);
    let paths = ExecPathContext {
        output_base: output_base.path_string().to_string(),
        workspace_dir: workspace_dir.path_string().to_string(),
        working_dir: cwd.path_string().to_string(),
    };
    zel_server::register_builtins_install_base(&install_base);
    let dirs = ServerDirectories {
        workspace_dir,
        output_base,
        install_base,
        output_user_root,
    };
    let runtime = ServerRuntime::new(dirs, fs, std::process::id());
    let resp = runtime.dispatch_command(&run_req, "batch-cookie");
    drop(client_locks);
    let _ = stdout_writer.write_all(&resp.standard_output);
    let _ = stderr_writer.write_all(&resp.standard_error);
    *exec_request = resp
        .exec_request
        .clone()
        .map(|request| PendingExec { request, paths });
    resp.exit_code
}

/// Digest of the running binary (`install_md5`): the install base is derived from it so that a
/// new binary never reuses (or talks to a server of) an older installation.
pub fn binary_install_md5() -> String {
    static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            if let Ok(v) = std::env::var("ZEL_INSTALL_MD5_OVERRIDE") {
                return v;
            }
            let Ok(exe) = std::env::current_exe() else {
                return zel_util::md5::hex_digest(zel_server::build_label().as_bytes());
            };
            // Memoize the (slow-in-debug) content digest keyed by path, size and mtime.
            let meta = std::fs::metadata(&exe).ok();
            let key = meta.as_ref().map(|m| {
                let mtime = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                zel_util::md5::hex_digest(
                    format!("{}|{}|{}", exe.display(), m.len(), mtime).as_bytes(),
                )
            });
            let cache_dir = std::env::temp_dir().join(format!(
                "zel-install-md5-{}",
                std::env::var("USER").unwrap_or_default()
            ));
            if let Some(k) = &key {
                if let Ok(v) = std::fs::read_to_string(cache_dir.join(k)) {
                    if v.len() == 32 {
                        return v;
                    }
                }
            }
            let digest = match std::fs::read(&exe) {
                Ok(bytes) => zel_util::md5::hex_digest(&bytes),
                Err(_) => zel_util::md5::hex_digest(zel_server::build_label().as_bytes()),
            };
            if let Some(k) = &key {
                let _ = std::fs::create_dir_all(&cache_dir);
                let _ = std::fs::write(cache_dir.join(k), &digest);
            }
            digest
        })
        .clone()
}

#[allow(clippy::too_many_arguments)]
/// The effective boolean value of a startup option (`--flag`, `--noflag`, `--flag=false`).
pub fn startup_flag(startup: &StartupOptions, name: &str, default: bool) -> bool {
    startup
        .parsed_options
        .get(name)
        .and_then(|d| d.raw_values.last())
        .map(|v| {
            !matches!(
                v.to_ascii_lowercase().as_str(),
                "false" | "0" | "no" | "f" | "n"
            )
        })
        .unwrap_or(default)
}

/// `--failure_detail_out`: writes the serialized `FailureDetail` of a failed command.
fn write_failure_detail(
    startup: &StartupOptions,
    detail: Option<&zel_proto::failure_details::FailureDetail>,
) {
    let path_str = startup
        .failure_detail_out
        .as_ref()
        .map(|p| p.path_string().to_string())
        .or_else(|| {
            startup
                .parsed_options
                .get("failure_detail_out")
                .and_then(|d| d.raw_values.last().cloned())
        });
    let Some(d) = path_str else {
        return;
    };
    if d.is_empty() {
        return;
    }
    if let Some(detail) = detail {
        let _ = std::fs::write(d, detail.encode_to_vec());
    }
}

#[allow(clippy::too_many_arguments)]
fn run_with_daemon<O: Write, E: Write>(
    startup: &StartupOptions,
    exe: std::path::PathBuf,
    mut run_req: RunRequest,
    paths: ExecPathContext,
    output_user_root: &str,
    locks: daemon_client::ClientLocks,
    stdout_writer: &mut O,
    stderr_writer: &mut E,
    exec_request: &mut Option<PendingExec>,
) -> i32 {
    let install_md5 = binary_install_md5();
    let user = client_user_name();
    let home = client_home_dir();
    let install_base = startup.resolve_install_base(&install_md5, &user, home.as_deref());
    let spec = daemon_client::ServerSpec {
        exe,
        startup,
        workspace_dir: &paths.workspace_dir,
        output_base: &paths.output_base,
        install_base: install_base.path_string(),
        output_user_root,
        install_md5: &install_md5,
    };
    let debug = startup_flag(startup, "client_debug", false);
    let is_shutdown = run_req.arg.first().is_some_and(|a| a == b"shutdown");
    let server =
        match daemon_client::connect_or_start_for_command(&spec, is_shutdown, stderr_writer) {
            Ok(Some(s)) => s,
            Ok(None) => return 0,
            Err((code, msg)) => {
                let _ = writeln!(stderr_writer, "FATAL: {msg}");
                return code;
            }
        };
    if run_req.arg.len() >= 2 {
        run_req.arg.insert(
            1,
            format!("--restart_reason={}", server.restart_reason).into_bytes(),
        );
    }
    if debug {
        let _ = writeln!(
            stderr_writer,
            "INFO: connected to server pid={} at {}",
            server.info.pid, server.info.address
        );
    }
    daemon_client::set_product_name(&{
        let mut n = startup.product_name.clone();
        if let Some(c) = n.get_mut(0..1) {
            c.make_ascii_uppercase();
        }
        n
    });
    let outcome = daemon_client::run_command(
        &server.info,
        &run_req,
        stdout_writer,
        stderr_writer,
        spec.connect_timeout(),
        Some(locks),
    );
    if let Some(status) = outcome.abrupt {
        return resolve_abrupt_exit_code(
            std::path::Path::new(&paths.output_base),
            &spec.jvm_out(),
            status.code,
            &status.message,
            stderr_writer,
        );
    }
    let resp = outcome.response;
    write_failure_detail(startup, resp.failure_detail.as_ref());
    if resp.termination_expected {
        daemon_client::await_server_exit(&spec.server_dir(), server.info.pid);
    }
    *exec_request = resp
        .exec_request
        .clone()
        .map(|request| PendingExec { request, paths });
    resp.exit_code
}

fn run_background_daemon(args: &[String]) -> i32 {
    zel_server::sys::ignore_signal(zel_server::sys::SIGHUP);
    let mut workspace_dir = PathFragment::create("/");
    let mut output_base = PathFragment::create("/tmp/zel-ob");
    let mut install_base = PathFragment::create("/tmp/zel-ib");
    let mut output_user_root = PathFragment::create("/tmp/zel-root");
    let mut cfg = zel_server::daemon::DaemonConfig {
        request_cookie: "cookie-req".to_string(),
        response_cookie: "cookie-resp".to_string(),
        max_idle_secs: zel_options::startup::default_max_idle_secs(),
        shutdown_on_low_sys_mem: false,
        idle_server_tasks: true,
    };
    let mut command_port: u16 = 0;
    let truthy = |v: &str| !matches!(v, "false" | "0" | "no");
    for arg in args {
        if let Some(v) = arg.strip_prefix("--workspace_directory=") {
            workspace_dir = PathFragment::create(v);
        } else if let Some(v) = arg.strip_prefix("--output_base=") {
            output_base = PathFragment::create(v);
        } else if let Some(v) = arg.strip_prefix("--install_base=") {
            install_base = PathFragment::create(v);
        } else if let Some(v) = arg.strip_prefix("--output_user_root=") {
            output_user_root = PathFragment::create(v);
        } else if let Some(v) = arg.strip_prefix("--request_cookie=") {
            cfg.request_cookie = v.to_string();
        } else if let Some(v) = arg.strip_prefix("--response_cookie=") {
            cfg.response_cookie = v.to_string();
        } else if let Some(v) = arg.strip_prefix("--max_idle_secs=") {
            cfg.max_idle_secs = v.parse().unwrap_or(cfg.max_idle_secs);
        } else if let Some(v) = arg.strip_prefix("--command_port=") {
            command_port = v.parse().unwrap_or(0);
        } else if let Some(v) = arg.strip_prefix("--shutdown_on_low_sys_mem=") {
            cfg.shutdown_on_low_sys_mem = truthy(v);
        } else if let Some(v) = arg.strip_prefix("--idle_server_tasks=") {
            cfg.idle_server_tasks = truthy(v);
        } else if let Some(v) = arg.strip_prefix("--unlimit_coredumps=") {
            if truthy(v) {
                zel_server::sys::unlimit_coredumps();
            }
        } else if let Some(v) = arg.strip_prefix("--macos_qos_class=") {
            zel_server::sys::set_macos_qos_class(v);
        } else if let Some(v) = arg.strip_prefix("--batch_cpu_scheduling=") {
            if truthy(v) {
                zel_server::sys::set_batch_cpu_scheduling();
            }
        } else if let Some(v) = arg.strip_prefix("--io_nice_level=") {
            zel_server::sys::set_io_nice_level(v.parse().unwrap_or(-1));
        } else if let Some(v) = arg.strip_prefix("--product_name=") {
            zel_server::commands::set_product_name(&v.to_ascii_lowercase());
        } else if let Some(v) = arg.strip_prefix("--install_md5=") {
            zel_server::commands::set_install_md5(v);
        }
    }

    // Prefer the IPv6 loopback (`[::1]`) and fall back to IPv4 when it is unavailable.
    let Ok(listener) = TcpListener::bind(("::1", command_port))
        .or_else(|_| TcpListener::bind(("127.0.0.1", command_port)))
    else {
        return ExitCode::LOCAL_ENVIRONMENTAL_ERROR.numeric_exit_code();
    };
    let ib_path = std::path::Path::new(install_base.path_string());
    if ib_path.is_dir() {
        let _ = zel_sandbox::sandbox::ensure_embedded_sandbox_tools(ib_path);
    }
    zel_server::register_builtins_install_base(&install_base);
    let runtime =
        create_default_runtime(workspace_dir, output_base, install_base, output_user_root);
    match zel_server::daemon::serve_grpc(listener, runtime, cfg) {
        Ok(()) => 0,
        Err(e)
            if e.get_ref().is_some_and(
                <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                    zel_server::daemon::PidFileLost,
                >,
            ) =>
        {
            eprintln!("FATAL: {e}");
            ExitCode::BLAZE_INTERNAL_ERROR.numeric_exit_code()
        }
        Err(e) => {
            eprintln!("FATAL: server failed: {e}");
            ExitCode::LOCAL_ENVIRONMENTAL_ERROR.numeric_exit_code()
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_detached_daemon(
    exe_path: &std::path::Path,
    startup: &StartupOptions,
    workspace_dir: &PathFragment,
    output_base: &PathFragment,
    install_base: &PathFragment,
    output_user_root: &PathFragment,
    request_cookie: &str,
    response_cookie: &str,
) -> io::Result<u32> {
    let _ = startup;
    let mut cmd = Command::new(exe_path);
    cmd.arg("--internal_server_daemon")
        .arg(format!("--workspace_directory={workspace_dir}"))
        .arg(format!("--output_base={output_base}"))
        .arg(format!("--install_base={install_base}"))
        .arg(format!("--output_user_root={output_user_root}"))
        .arg(format!("--request_cookie={request_cookie}"))
        .arg(format!("--response_cookie={response_cookie}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            zel_server::sys::setsid_and_ignore_sighup();
            Ok(())
        });
    }
    #[cfg(windows)]
    let child = {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        daemon_client::spawn_without_inherited_stdio(&mut cmd)?
    };
    #[cfg(not(windows))]
    let child = cmd.spawn()?;
    Ok(child.id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_vfs::InMemoryFileSystem;

    #[test]
    fn hidden_cmd_exe_env_names_are_not_forwarded() {
        assert!(!is_forwardable_env_name("=C:"));
        assert!(!is_forwardable_env_name("=ExitCode"));
        assert!(!is_forwardable_env_name(""));
        assert!(is_forwardable_env_name("PATH"));
        assert!(is_forwardable_env_name("ProgramFiles(x86)"));
    }

    #[test]
    fn test_end_to_end_cli_commands() {
        let fs = Arc::new(InMemoryFileSystem::default());
        let ws = PathFragment::create("/workspace");
        fs.create_directory_and_parents(&ws).unwrap();
        fs.write_file(
            &ws.get_relative_str("MODULE.bazel"),
            b"module(name = \"my_ws\", version = \"1.0.0\")\n",
        )
        .unwrap();
        fs.write_file(&ws.get_relative_str(".bazelrc"), b"build:opt -c opt\n")
            .unwrap();

        let pkg = ws.get_relative_str("app");
        fs.create_directory_and_parents(&pkg).unwrap();
        fs.write_file(
            &pkg.get_relative_str("BUILD.bazel"),
            b"filegroup(name = \"hello\", srcs = [\"hello.cc\"])\n",
        )
        .unwrap();

        // 1. Test `bazel version`
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_cli(
            &["--batch".to_string(), "version".to_string()],
            &ws,
            Arc::clone(&fs) as Arc<dyn FileSystem>,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert!(String::from_utf8_lossy(&out).contains("Build label: 9.3.2"));

        // 2. Test `bazel canonicalize-flags -- --config=opt`
        out.clear();
        err.clear();
        let code = execute_cli(
            &[
                "--batch".to_string(),
                "canonicalize-flags".to_string(),
                "--".to_string(),
                "--config=opt".to_string(),
            ],
            &ws,
            Arc::clone(&fs) as Arc<dyn FileSystem>,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8_lossy(&out).trim(), "--config=opt");

        // 3. Test `bazel query //app/...`
        out.clear();
        err.clear();
        let code = execute_cli(
            &[
                "--batch".to_string(),
                "query".to_string(),
                "//app/...".to_string(),
            ],
            &ws,
            Arc::clone(&fs) as Arc<dyn FileSystem>,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(String::from_utf8_lossy(&out).trim(), "//app:hello");
    }

    #[test]
    fn cli_leaf_workspace_boundary_help_and_abrupt_exit_parity() {
        let fs = Arc::new(InMemoryFileSystem::default());
        // A directory named `WORKSPACE` or `MODULE.bazel` is NOT a workspace boundary, and `/` is never a workspace root.
        let fake_ws = PathFragment::create("/not_a_ws/sub");
        fs.create_directory_and_parents(&PathFragment::create("/not_a_ws/WORKSPACE"))
            .unwrap();
        fs.create_directory_and_parents(&PathFragment::create("/not_a_ws/MODULE.bazel"))
            .unwrap();
        fs.create_directory_and_parents(&fake_ws).unwrap();
        assert_eq!(find_workspace_root_opt(fs.as_ref(), &fake_ws), None);

        let ws = PathFragment::create("/real_ws");
        fs.create_directory_and_parents(&ws).unwrap();
        fs.write_file(
            &ws.get_relative_str("MODULE.bazel"),
            b"module(name = 'x')\n",
        )
        .unwrap();
        assert_eq!(find_workspace_root_opt(fs.as_ref(), &ws), Some(ws.clone()));

        // `zel leaf` prints the basil leaf ASCII art and exits 0.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_cli(
            &["leaf".to_string()],
            &ws,
            Arc::clone(&fs) as Arc<dyn FileSystem>,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8_lossy(&out), BASIL_LEAF);

        // `-help build` prints help for `build` rather than dropping trailing args.
        out.clear();
        err.clear();
        let code = execute_cli(
            &[
                "--batch".to_string(),
                "-help".to_string(),
                "build".to_string(),
            ],
            &ws,
            Arc::clone(&fs) as Arc<dyn FileSystem>,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0);
        assert!(String::from_utf8_lossy(&out).contains("Usage:"));

        // Explicit empty command `""` fails before rc loading with exit code 2.
        out.clear();
        err.clear();
        let code = execute_cli(
            &["--batch".to_string(), String::new()],
            &ws,
            Arc::clone(&fs) as Arc<dyn FileSystem>,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 2);
        assert!(String::from_utf8_lossy(&err).contains("Command cannot be the empty string."));

        // OOM and abrupt-exit sentinel files in `output_base`.
        let ob = std::env::temp_dir().join(format!("zel-abrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ob);
        std::fs::create_dir_all(&ob).unwrap();
        let jvm_out = ob.join("jvm.out");
        err.clear();
        assert_eq!(
            resolve_abrupt_exit_code(&ob, &jvm_out, 14, "disconnected", &mut err),
            37
        );
        std::fs::write(ob.join("exit_code_to_use_on_abrupt_exit"), "45\n").unwrap();
        err.clear();
        let c = resolve_abrupt_exit_code(&ob, &jvm_out, 14, "disconnected", &mut err);
        assert_eq!(c, 45);
        assert!(!ob.join("exit_code_to_use_on_abrupt_exit").exists());
        std::fs::write(ob.join("blaze_oomed"), "").unwrap();
        err.clear();
        let c = resolve_abrupt_exit_code(&ob, &jvm_out, 14, "disconnected", &mut err);
        assert_eq!(c, 33);
        assert!(String::from_utf8_lossy(&err).contains("ran out of memory and crashed."));
        assert!(!ob.join("blaze_oomed").exists());
        let _ = std::fs::remove_dir_all(&ob);
    }

    #[test]
    fn script_path_replaces_directory_junction_or_symlink_without_touching_target() {
        let dir = std::env::temp_dir().join(format!("zel-script-junc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target_dir = dir.join("target_dir");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::write(target_dir.join("keep.txt"), b"intact").unwrap();

        let script_link = dir.join("run_script.sh");
        zel_vfs::create_directory_junction_or_symlink(&target_dir, &script_link).unwrap();

        let pending = PendingExec {
            request: zel_proto::command_server::ExecRequest {
                script_path: Some(zel_proto::command_server::ScriptPath {
                    script_path: script_link.to_string_lossy().into_owned().into_bytes(),
                    script_contents: b"#!/bin/sh\necho ok\n".to_vec(),
                }),
                ..Default::default()
            },
            paths: ExecPathContext::default(),
        };
        assert_eq!(perform_exec_request(&pending), 0);
        assert_eq!(
            std::fs::read(&script_link).unwrap(),
            b"#!/bin/sh\necho ok\n"
        );
        assert_eq!(
            std::fs::read(target_dir.join("keep.txt")).unwrap(),
            b"intact"
        );
        assert!(!std::fs::symlink_metadata(&script_link)
            .unwrap()
            .file_type()
            .is_symlink());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_canonical_paths_preserve_unc_shares_for_workspace_discovery() {
        let drive = zel_vfs::strip_windows_nt_prefix(r"\\?\C:\Users\runner\ws\pkg");
        assert_eq!(drive.as_ref(), r"C:\Users\runner\ws\pkg");
        let drive_frag = PathFragment::create(&drive);
        assert!(drive_frag.is_absolute());
        assert_eq!(drive_frag.path_string(), "C:/Users/runner/ws/pkg");

        let unc = zel_vfs::strip_windows_nt_prefix(r"\\?\UNC\fileserver\share\team\ws\sub");
        assert_eq!(unc.as_ref(), r"\\fileserver\share\team\ws\sub");
        let unc_lower = zel_vfs::strip_windows_nt_prefix(r"\\?\unc\fileserver\share\team\ws\sub");
        assert_eq!(unc_lower.as_ref(), r"\\fileserver\share\team\ws\sub");

        let fs = zel_vfs::InMemoryFileSystem::default();
        let ws_root = PathFragment::create(r"\\fileserver\share\team\ws");
        fs.create_directory_and_parents(&ws_root.get_relative_str("sub"))
            .unwrap();
        fs.write_file(
            &ws_root.get_relative_str("MODULE.bazel"),
            b"module(name = \"unc_ws\")\n",
        )
        .unwrap();
        let unc_cwd = PathFragment::create(&unc);
        assert_eq!(
            find_workspace_root_opt(&fs, &unc_cwd),
            Some(ws_root.clone())
        );

        // Forward-slash UNC paths (from `.bazelrc` where `\` is an escape, `--output_base`,
        // `--client_cwd`, or re-parsing `PathFragment::path_string()` on Windows) must stay on
        // the `//fileserver/share/...` UNC share instead of collapsing to `/fileserver/share/...`.
        let reparsed_ws =
            PathFragment::create_for_os(ws_root.path_string(), zel_vfs::OsPathPolicy::Windows);
        assert_eq!(reparsed_ws, ws_root);
        let rc_cwd = PathFragment::create_for_os(
            "//fileserver/share/team/ws/sub",
            zel_vfs::OsPathPolicy::Windows,
        );
        assert_eq!(find_workspace_root_opt(&fs, &rc_cwd), Some(ws_root.clone()));
        assert_eq!(rc_cwd.relative_to(&ws_root).unwrap().path_string(), "sub");

        let rc_output_base =
            PathFragment::create_for_os("//fileserver/share/ob", zel_vfs::OsPathPolicy::Windows);
        assert_eq!(rc_output_base.drive_str_length(), 2);
        let execroot = PathFragment::create_for_os(
            rc_output_base.get_relative_str("execroot").path_string(),
            zel_vfs::OsPathPolicy::Windows,
        );
        assert_eq!(execroot.path_string(), "//fileserver/share/ob/execroot");
        assert_eq!(execroot.drive_str_length(), 2);
    }

    #[test]
    fn test_version_resolution_precedence_and_files() {
        let fs = Arc::new(InMemoryFileSystem::default());
        let ws = PathFragment::create("/workspace");
        fs.create_directory_and_parents(&ws).unwrap();
        fs.write_file(
            &ws.get_relative_str("MODULE.zel"),
            b"module(name = \"ws\")\n",
        )
        .unwrap();
        fs.write_file(&ws.get_relative_str(".bazelversion"), b"# comment\n8.0.0\n")
            .unwrap();

        let mut env = BazeliskEnv {
            current_version: "0.0.1".to_string(),
            os_name: "darwin".to_string(),
            arch_name: "arm64".to_string(),
            raw_arch_name: "aarch64".to_string(),
            ..BazeliskEnv::default()
        };

        // 1. .bazelversion is picked up when .zelversion and env vars are absent
        let spec = resolve_version_spec(fs.as_ref(), &ws, &ws, &env).unwrap();
        assert_eq!(spec.version, "8.0.0");
        assert_eq!(
            spec.source,
            VersionSource::BazelVersionFile(ws.get_relative_str(".bazelversion"))
        );

        // 2. .zelversion takes precedence over .bazelversion
        fs.write_file(&ws.get_relative_str(".zelversion"), b"0.0.2\n")
            .unwrap();
        let spec = resolve_version_spec(fs.as_ref(), &ws, &ws, &env).unwrap();
        assert_eq!(spec.version, "0.0.2");
        assert_eq!(
            spec.source,
            VersionSource::ZelVersionFile(ws.get_relative_str(".zelversion"))
        );

        // 3. USE_BAZEL_VERSION takes precedence over .zelversion and .bazelversion
        env.use_bazel_version = Some("9.1.0".to_string());
        let spec = resolve_version_spec(fs.as_ref(), &ws, &ws, &env).unwrap();
        assert_eq!(spec.version, "9.1.0");
        assert_eq!(spec.source, VersionSource::UseBazelVersionEnv);

        // 4. USE_ZEL_VERSION takes highest precedence
        env.use_zel_version = Some("v0.0.3".to_string());
        let spec = resolve_version_spec(fs.as_ref(), &ws, &ws, &env).unwrap();
        assert_eq!(spec.version, "v0.0.3");
        assert_eq!(spec.source, VersionSource::UseZelVersionEnv);
    }

    #[test]
    fn test_version_enforcement_and_sibling_delegation() {
        let fs = Arc::new(InMemoryFileSystem::default());
        let ws = PathFragment::create("/workspace");
        let bin_dir = PathFragment::create("/usr/local/bin");
        fs.create_directory_and_parents(&ws).unwrap();
        fs.create_directory_and_parents(&bin_dir).unwrap();
        fs.write_file(&ws.get_relative_str("MODULE.bazel"), b"")
            .unwrap();
        fs.write_file(&ws.get_relative_str(".zelversion"), b"0.0.2\n")
            .unwrap();

        let env = BazeliskEnv {
            current_exe: Some(bin_dir.get_relative_str("zel")),
            current_version: "0.0.1".to_string(),
            no_download: true,
            os_name: "darwin".to_string(),
            arch_name: "arm64".to_string(),
            raw_arch_name: "aarch64".to_string(),
            ..BazeliskEnv::default()
        };

        // 1. Missing required version with no_download=true produces a version enforcement error
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_cli_with_env(
            &["--batch".to_string(), "version".to_string()],
            &ws,
            Arc::clone(&fs) as Arc<dyn FileSystem>,
            &env,
            &mut out,
            &mut err,
        );
        assert_ne!(code, 0);
        let err_str = String::from_utf8_lossy(&err);
        assert!(err_str.contains("requires Zel version '0.0.2'"));

        // 2. Installing sibling binary `zel-0.0.2-darwin-arm64` resolves to ExecExternal
        let sibling = bin_dir.get_relative_str("zel-0.0.2-darwin-arm64");
        fs.write_file(&sibling, b"#!/bin/sh\n").unwrap();
        let action = plan_invocation(fs.as_ref(), &ws, &ws, &["build".to_string()], &env).unwrap();
        match action {
            LauncherAction::ExecExternal { program, .. } => {
                assert_eq!(program, sibling);
            }
            other => panic!("Expected ExecExternal, got {other:?}"),
        }

        // 3. Matching version runs in-process without external delegation
        fs.write_file(&ws.get_relative_str(".zelversion"), b"v0.0.1\n")
            .unwrap();
        let action = plan_invocation(fs.as_ref(), &ws, &ws, &["build".to_string()], &env).unwrap();
        assert!(matches!(action, LauncherAction::RunInProcess { .. }));
    }

    #[test]
    fn test_auto_download_and_sha256_verification() {
        let fs = Arc::new(InMemoryFileSystem::default());
        let ws = PathFragment::create("/workspace");
        let mirror = PathFragment::create("/mirror/releases");
        let cache_home = PathFragment::create("/cache/zel-home");
        fs.create_directory_and_parents(&ws).unwrap();
        fs.create_directory_and_parents(&mirror.get_relative_str("9.3.1"))
            .unwrap();
        fs.write_file(&ws.get_relative_str("MODULE.bazel"), b"")
            .unwrap();
        fs.write_file(&ws.get_relative_str(".bazelversion"), b"9.3.1\n")
            .unwrap();

        let fake_bin_bytes = b"fake-zel-9.3.1-binary-payload";
        let fake_sha = zel_util::sha256::hex_digest(fake_bin_bytes);
        let release_art = mirror
            .get_relative_str("9.3.1")
            .get_relative_str("zel-9.3.1-linux-x86_64");
        let release_sha = mirror
            .get_relative_str("9.3.1")
            .get_relative_str("zel-9.3.1-linux-x86_64.sha256");
        fs.write_file(&release_art, fake_bin_bytes).unwrap();
        fs.write_file(
            &release_sha,
            format!("{fake_sha}  zel-9.3.1-linux-x86_64\n").as_bytes(),
        )
        .unwrap();

        let mut env = BazeliskEnv {
            current_version: "0.0.1".to_string(),
            base_url: Some(format!("file://{}", mirror)),
            home_dir: Some(cache_home.clone()),
            os_name: "linux".to_string(),
            arch_name: "x86_64".to_string(),
            raw_arch_name: "x86_64".to_string(),
            ..BazeliskEnv::default()
        };

        let action = plan_invocation(fs.as_ref(), &ws, &ws, &["info".to_string()], &env).unwrap();
        let expected_cached = cache_home
            .get_relative_str("downloads/zel")
            .get_relative_str("zel-9.3.1-linux-x86_64");
        match action {
            LauncherAction::ExecExternal { program, .. } => {
                assert_eq!(program, expected_cached);
            }
            other => panic!("Expected ExecExternal, got {other:?}"),
        }
        assert_eq!(
            fs.read_file(&expected_cached).unwrap(),
            fake_bin_bytes.to_vec()
        );

        // Verify tampered SHA-256 is rejected
        env.verify_sha256 =
            Some("0000000000000000000000000000000000000000000000000000000000000000".to_string());
        let err = plan_invocation(fs.as_ref(), &ws, &ws, &["info".to_string()], &env).unwrap_err();
        assert!(err.contains("SHA-256 checksum mismatch"));
    }

    #[test]
    fn test_workspace_wrapper_delegation_and_fallback_env() {
        let fs = Arc::new(InMemoryFileSystem::default());
        let ws = PathFragment::create("/workspace");
        let tools_dir = ws.get_relative_str("tools");
        let exe_path = PathFragment::create("/usr/local/bin/zel");
        fs.create_directory_and_parents(&tools_dir).unwrap();
        fs.write_file(&ws.get_relative_str("MODULE.bazel"), b"")
            .unwrap();
        let wrapper = tools_dir.get_relative_str("zel");
        fs.write_file(&wrapper, b"#!/bin/sh\nexec \"$ZEL_REAL\" \"$@\"\n")
            .unwrap();

        let env = BazeliskEnv {
            current_exe: Some(exe_path.clone()),
            current_version: "0.0.1".to_string(),
            fallback_version: Some((
                "USE_ZEL_FALLBACK_VERSION".to_string(),
                "warn:0.0.1".to_string(),
            )),
            ..BazeliskEnv::default()
        };

        let action = plan_invocation(fs.as_ref(), &ws, &ws, &["build".to_string()], &env).unwrap();
        match action {
            LauncherAction::ExecExternal {
                program,
                env_vars,
                spec,
                ..
            } => {
                assert_eq!(program, wrapper);
                assert!(spec.warn_message.is_some());
                assert!(env_vars.contains(&("ZEL_REAL".to_string(), exe_path.to_string())));
                assert!(env_vars.contains(&("BAZEL_REAL".to_string(), exe_path.to_string())));
                assert!(env_vars.contains(&("ZEL_SKIP_WRAPPER".to_string(), "true".to_string())));
                assert!(
                    env_vars.contains(&("BAZELISK_SKIP_WRAPPER".to_string(), "true".to_string()))
                );
            }
            other => panic!("Expected ExecExternal to tools/zel wrapper, got {other:?}"),
        }
    }

    #[test]
    fn test_bazeliskrc_and_bazelisk_cache_interoperability() {
        let fs = Arc::new(InMemoryFileSystem::default());
        let ws = PathFragment::create("/workspace");
        let bhome = PathFragment::create("/cache/bazelisk-home");
        fs.create_directory_and_parents(&ws).unwrap();
        fs.write_file(&ws.get_relative_str("MODULE.bazel"), b"")
            .unwrap();
        fs.write_file(
            &ws.get_relative_str(".bazeliskrc"),
            b"BAZELISK_BASE_URL=https://github.com/scottpledger/zel/releases/download\nBAZELISK_HOME=/cache/bazelisk-home\n",
        )
        .unwrap();
        fs.write_file(&ws.get_relative_str(".bazelversion"), b"9.3.1\n")
            .unwrap();

        let env = BazeliskEnv {
            current_version: "0.0.1".to_string(),
            no_download: true,
            os_name: "darwin".to_string(),
            arch_name: "arm64".to_string(),
            raw_arch_name: "aarch64".to_string(),
            ..BazeliskEnv::default()
        };

        // Populate Bazelisk's content-addressable cache (`downloads/metadata/...` + `downloads/sha256/<sha>/bin/bazel`)
        let payload = b"#!/bin/sh\necho \"bazel 9.3.1\"\n";
        let sha_bin = populate_bazelisk_cache_entry(
            fs.as_ref(),
            &bhome,
            "9.3.1",
            "https://github.com/scottpledger/zel/releases/download",
            payload,
            &env,
        )
        .unwrap();

        // `zel` resolves the binary from Bazelisk's metadata/sha256 cache configured via `.bazeliskrc`
        let action = plan_invocation(fs.as_ref(), &ws, &ws, &["info".to_string()], &env).unwrap();
        match action {
            LauncherAction::ExecExternal { program, .. } => {
                assert_eq!(program, sha_bin);
            }
            other => panic!("Expected ExecExternal to cached sha256 binary, got {other:?}"),
        }

        // When invoked by external `bazelisk` (`bazelisk_skip_wrapper = true`), `.bazelversion` was
        // already handled by `bazelisk`, so `zel` runs in-process.
        let mut under_bazelisk = env.clone();
        under_bazelisk.bazelisk_skip_wrapper = true;
        let action = plan_invocation(
            fs.as_ref(),
            &ws,
            &ws,
            &["info".to_string()],
            &under_bazelisk,
        )
        .unwrap();
        assert!(matches!(action, LauncherAction::RunInProcess { .. }));

        // If `.zelversion` is also present, `zel` enforces `.zelversion` even when invoked via `bazelisk`
        fs.write_file(&ws.get_relative_str(".zelversion"), b"9.3.1\n")
            .unwrap();
        let action = plan_invocation(
            fs.as_ref(),
            &ws,
            &ws,
            &["info".to_string()],
            &under_bazelisk,
        )
        .unwrap();
        match action {
            LauncherAction::ExecExternal { program, .. } => {
                assert_eq!(program, sha_bin);
            }
            other => panic!(
                "Expected ExecExternal when .zelversion differs under bazelisk, got {other:?}"
            ),
        }

        // Workspace `.bazeliskrc` (`USE_BAZEL_VERSION`) takes precedence over user home `.zeliskrc` (`USE_ZEL_VERSION`)
        let user_home = PathFragment::create("/home/user");
        fs.create_directory_and_parents(&user_home).unwrap();
        fs.write_file(
            &ws.get_relative_str(".bazeliskrc"),
            b"USE_BAZEL_VERSION=9.3.1\nBAZELISK_HOME=/cache/bazelisk-home\n",
        )
        .unwrap();
        fs.write_file(
            &user_home.get_relative_str(".zeliskrc"),
            b"USE_ZEL_VERSION=0.0.1\n",
        )
        .unwrap();
        let mut with_home_env = env.clone();
        with_home_env.user_home = Some(user_home);
        let merged = with_home_env.with_rc_files(fs.as_ref(), &ws);
        let spec = resolve_version_spec(fs.as_ref(), &ws, &ws, &merged).unwrap();
        assert_eq!(spec.version, "9.3.1");
        assert_eq!(spec.source, VersionSource::UseBazelVersionEnv);
    }
}
