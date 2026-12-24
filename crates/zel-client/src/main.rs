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

use std::io;
use std::path::Path;
use std::sync::Arc;
use zel_client::{execute_cli_with_exec, normalize_canonical_path, perform_exec_request};
use zel_vfs::{FileSystem, LocalFileSystem, PathFragment};

fn maybe_dispatch_embedded_tool() {
    let mut raw_args = std::env::args_os();
    let Some(arg0) = raw_args.next() else {
        return;
    };
    let Some(tool_name) = Path::new(&arg0).file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let stem = tool_name
        .strip_suffix(".exe")
        .or_else(|| tool_name.strip_suffix(".EXE"))
        .unwrap_or(tool_name);
    match stem {
        "linux-sandbox" | "zel-linux-sandbox" => {
            let mut argv = vec![arg0.to_string_lossy().into_owned()];
            argv.extend(raw_args.map(|a| a.to_string_lossy().into_owned()));
            zel_sandbox::linux_sandbox::main_entry(&argv);
        }
        "process-wrapper" | "zel-process-wrapper" => {
            let mut argv = vec![arg0.to_string_lossy().into_owned()];
            argv.extend(raw_args.map(|a| a.to_string_lossy().into_owned()));
            zel_sandbox::process_wrapper::main_entry(&argv);
        }
        _ => {}
    }
}

fn canonical_cwd() -> String {
    let Ok(cur) = std::env::current_dir() else {
        return "/".to_string();
    };
    let resolved = std::fs::canonicalize(&cur).unwrap_or(cur);
    normalize_canonical_path(&resolved)
}

fn main() {
    {
        #[cfg(windows)]
        use zel_client::daemon_client::run_async_expunge_leftover;
        use zel_server::commands::clean::run_async_deletion;
        let mut args = std::env::args_os().skip(1);
        let flag = args.next();
        let rest: Vec<_> = args.collect();
        let fail = |what: &str, e: std::io::Error| -> ! {
            eprintln!("ERROR: failed to delete {what}: {e}");
            std::process::exit(36);
        };
        match (flag.as_deref().and_then(|f| f.to_str()), rest.as_slice()) {
            (Some("--internal_async_clean"), [target]) => {
                if let Err(e) = run_async_deletion(Path::new(target)) {
                    fail(&Path::new(target).display().to_string(), e);
                }
                return;
            }
            #[cfg(windows)]
            (Some("--internal_async_expunge_leftover"), [target, pid, token]) => {
                let pid = pid.to_str().and_then(|p| p.parse::<i32>().ok());
                let (Some(pid), Some(token)) = (pid, token.to_str()) else {
                    eprintln!("ERROR: --internal_async_expunge_leftover: bad arguments");
                    std::process::exit(2);
                };
                if let Err(e) = run_async_expunge_leftover(Path::new(target), pid, token) {
                    fail(&Path::new(target).display().to_string(), e);
                }
                return;
            }
            (Some("--internal_async_clean"), _) => {
                eprintln!("ERROR: wrong number of arguments for internal helper");
                std::process::exit(2);
            }
            #[cfg(windows)]
            (Some("--internal_async_expunge_leftover"), _) => {
                eprintln!("ERROR: wrong number of arguments for internal helper");
                std::process::exit(2);
            }
            _ => {}
        }
    }
    maybe_dispatch_embedded_tool();
    if let Ok(exe) = std::env::current_exe() {
        zel_sandbox::sandbox::register_self_dispatch_exe(exe);
    }

    zel_server::sys::setup_std_streams();
    zel_server::sys::unlimit_resources();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let cwd = PathFragment::create(&canonical_cwd());
    let fs = Arc::new(LocalFileSystem::default());

    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let proc_env = zel_client::BazeliskEnv::from_process_env();
    let is_host_fs = proc_env
        .current_exe
        .as_ref()
        .is_some_and(|exe| fs.exists(exe, true));
    let env = if is_host_fs {
        proc_env
    } else {
        zel_client::BazeliskEnv::default()
    };

    let mut pending = None;
    let mut exit_code = execute_cli_with_exec(
        &args,
        &cwd,
        fs,
        &env,
        &mut stdout,
        &mut stderr,
        &mut pending,
    );
    if exit_code == 0 {
        if let Some(p) = pending {
            use std::io::Write;
            let _ = stdout.flush();
            let _ = stderr.flush();
            exit_code = perform_exec_request(&p);
        }
    }
    std::process::exit(exit_code);
}
