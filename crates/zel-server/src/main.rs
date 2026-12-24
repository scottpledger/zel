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

use std::net::TcpListener;
use zel_server::{create_default_runtime, serve_command_server};
use zel_vfs::PathFragment;

fn main() {
    // `clean --async` re-executes the running binary, which may be this standalone server.
    {
        let mut raw = std::env::args_os().skip(1);
        if raw.next().is_some_and(|f| f == "--internal_async_clean") {
            let rest: Vec<_> = raw.collect();
            let [target] = rest.as_slice() else {
                eprintln!("ERROR: wrong number of arguments for internal helper");
                std::process::exit(2);
            };
            if let Err(e) =
                zel_server::commands::clean::run_async_deletion(std::path::Path::new(target))
            {
                eprintln!(
                    "ERROR: failed to delete {}: {e}",
                    std::path::Path::new(target).display()
                );
                std::process::exit(36);
            }
            return;
        }
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut workspace_dir = PathFragment::create(
        &std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".to_string()),
    );
    let mut output_base = PathFragment::create("/tmp/zel-ob");
    let mut install_base = PathFragment::create("/tmp/zel-ib");
    let mut output_user_root = PathFragment::create("/tmp/zel-root");
    let mut port: u16 = 0;
    let mut request_cookie = "default_req_cookie".to_string();
    let mut response_cookie = "default_resp_cookie".to_string();

    for arg in &args {
        if let Some(v) = arg.strip_prefix("--workspace_directory=") {
            workspace_dir = PathFragment::create(v);
        } else if let Some(v) = arg.strip_prefix("--output_base=") {
            output_base = PathFragment::create(v);
        } else if let Some(v) = arg.strip_prefix("--install_base=") {
            install_base = PathFragment::create(v);
        } else if let Some(v) = arg.strip_prefix("--output_user_root=") {
            output_user_root = PathFragment::create(v);
        } else if let Some(v) = arg.strip_prefix("--port=") {
            port = v.parse().unwrap_or(0);
        } else if let Some(v) = arg.strip_prefix("--request_cookie=") {
            request_cookie = v.to_string();
        } else if let Some(v) = arg.strip_prefix("--response_cookie=") {
            response_cookie = v.to_string();
        }
    }

    let listener = TcpListener::bind(("127.0.0.1", port)).expect("Failed to bind CommandServer");
    zel_server::register_builtins_install_base(&install_base);
    let runtime =
        create_default_runtime(workspace_dir, output_base, install_base, output_user_root);
    if let Err(e) = serve_command_server(listener, runtime, request_cookie, response_cookie) {
        eprintln!("FATAL: CommandServer failed: {e}");
        std::process::exit(36);
    }
}
