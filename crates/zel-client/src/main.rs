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
use zel_vfs::{LocalFileSystem, PathFragment};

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
    #[cfg(windows)]
    {
        let mut args = std::env::args_os().skip(1);
        if args.next().as_deref() == Some(std::ffi::OsStr::new("--internal_async_clean")) {
            let Some(target) = args.next() else {
                eprintln!("ERROR: --internal_async_clean requires a directory");
                std::process::exit(2);
            };
            let target = Path::new(&target);
            let result = match args.next() {
                None => zel_server::commands::clean::run_async_deletion(target),
                Some(mode)
                    if mode == std::ffi::OsStr::new("--expunge_after_server_exit") =>
                {
                    let Some(pid) = args.next().and_then(|pid| pid.to_string_lossy().parse().ok())
                    else {
                        eprintln!("ERROR: invalid expunge server PID");
                        std::process::exit(2);
                    };
                    let Some(marker) = args.next() else {
                        eprintln!("ERROR: missing output-base expunge marker");
                        std::process::exit(2);
                    };
                    if args.next().is_some() {
                        eprintln!("ERROR: unexpected async-clean arguments");
                        std::process::exit(2);
                    }
                    zel_server::commands::clean::run_async_expunge_deletion(
                        target,
                        pid,
                        Path::new(&marker),
                    )
                }
                Some(_) => {
                    eprintln!("ERROR: invalid async-clean mode");
                    std::process::exit(2);
                }
            };
            if let Err(e) = result {
                eprintln!(
                    "ERROR: failed to clean {}: {e}",
                    target.display()
                );
                std::process::exit(36);
            }
            return;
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
    let mut pending = None;
    let mut exit_code =
        execute_cli_with_exec(&args, &cwd, fs, &mut stdout, &mut stderr, &mut pending);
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
