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

#[cfg(feature = "alloc-trace")]
mod alloc_trace;

#[cfg(all(
    not(feature = "alloc-trace"),
    any(
        target_os = "linux",
        all(target_os = "macos", feature = "heap-profile")
    )
))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(all(
    feature = "alloc-trace",
    any(
        target_os = "linux",
        all(target_os = "macos", feature = "heap-profile")
    )
))]
#[global_allocator]
static GLOBAL: alloc_trace::Tracing<tikv_jemallocator::Jemalloc> =
    alloc_trace::Tracing(tikv_jemallocator::Jemalloc);

#[cfg(all(
    feature = "alloc-trace",
    not(any(
        target_os = "linux",
        all(target_os = "macos", feature = "heap-profile")
    ))
))]
#[global_allocator]
static GLOBAL: alloc_trace::Tracing<std::alloc::System> = alloc_trace::Tracing(std::alloc::System);

/// Heap-profiling builds: dump a jemalloc profile whenever `$ZEL_HEAP_DUMP_DIR/request` is
/// (re)written, so `jeprof` can attribute live memory to allocation call sites at a chosen moment
/// of a build. The client and the server daemon both run this watcher (the environment is
/// inherited), so each process writes its own `heap.<pid>.<n>.<name>.heap` and leaves the request
/// file alone: take the largest dump for the daemon. Needs `MALLOC_CONF=prof:true,...`.
#[cfg(feature = "heap-profile")]
fn start_heap_dump_watcher() {
    let Some(dir) = std::env::var_os("ZEL_HEAP_DUMP_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::thread::spawn(move || {
        let mut n = 0u32;
        let mut seen: Option<std::time::SystemTime> = None;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let req = dir.join("request");
            let Ok(modified) = std::fs::metadata(&req).and_then(|m| m.modified()) else {
                continue;
            };
            if seen == Some(modified) {
                continue;
            }
            seen = Some(modified);
            let name = std::fs::read_to_string(&req).unwrap_or_default();
            let name = name.trim();
            let out = dir.join(format!(
                "heap.{}.{n}.{}.heap",
                std::process::id(),
                if name.is_empty() { "dump" } else { name }
            ));
            n += 1;
            let mut c = std::ffi::CString::new(out.to_string_lossy().as_bytes())
                .unwrap()
                .into_bytes_with_nul();
            let p = c.as_mut_ptr() as *const std::ffi::c_char;
            // SAFETY: `prof.dump` takes a NUL-terminated C string path.
            let r = unsafe { tikv_jemalloc_ctl::raw::write(b"prof.dump\0", p) };
            eprintln!("heap dump {}: {r:?}", out.display());
            write_allocator_stats(&out.with_extension("stats"));
        }
    });
}

/// Writes jemalloc's own accounting next to a heap dump. `allocated` is what the program holds,
/// `active` rounds that up to pages, `resident` is what the allocator keeps mapped and touched, and
/// `retained` is address space it keeps for reuse: a `resident` far above `allocated` is allocator
/// overhead (fragmentation, dirty pages awaiting decay), not live data.
#[cfg(feature = "heap-profile")]
fn write_allocator_stats(path: &std::path::Path) {
    use tikv_jemalloc_ctl::{epoch, stats};
    let _ = epoch::advance();
    let line = format!(
        "allocated={} active={} resident={} mapped={} retained={} metadata={}\n",
        stats::allocated::read().unwrap_or(0),
        stats::active::read().unwrap_or(0),
        stats::resident::read().unwrap_or(0),
        stats::mapped::read().unwrap_or(0),
        stats::retained::read().unwrap_or(0),
        stats::metadata::read().unwrap_or(0),
    );
    let _ = std::fs::write(path, line);
}

/// CPU-profiling builds: sample every thread's stack at 499 Hz (SIGPROF, process CPU time) and
/// write folded stacks (`thread;outer;...;inner count`, the input of `flamegraph.pl` and
/// `inferno-flamegraph`) to `$ZEL_CPU_PROFILE_DIR/cpu.<pid>.<n>.<name>.folded` whenever
/// `$ZEL_CPU_PROFILE_DIR/request` is (re)written. A request whose text is `reset` starts a new
/// sampling window instead of writing. The client and the daemon each run this (the
/// environment is inherited); take the daemon's file.
#[cfg(all(feature = "cpu-profile", unix))]
fn start_cpu_profile_watcher() {
    use std::io::Write;
    let Some(dir) = std::env::var_os("ZEL_CPU_PROFILE_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let start = || {
        pprof::ProfilerGuardBuilder::default()
            .frequency(499)
            .build()
            .ok()
    };
    let Some(first) = start() else {
        eprintln!("cpu profile: could not start the sampler");
        return;
    };
    let mut guard = Some(first);
    std::thread::spawn(move || {
        let mut n = 0u32;
        // A request file left by an earlier run is not a request for this process.
        let mut seen = std::fs::metadata(dir.join("request"))
            .and_then(|m| m.modified())
            .ok();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let req = dir.join("request");
            let Ok(modified) = std::fs::metadata(&req).and_then(|m| m.modified()) else {
                continue;
            };
            if seen == Some(modified) {
                continue;
            }
            seen = Some(modified);
            let name = std::fs::read_to_string(&req).unwrap_or_default();
            let name = name.trim();
            if name == "reset" {
                // pprof keeps one global profiler: stop the running one before starting another.
                drop(guard.take());
                guard = start();
                continue;
            }
            let Some(Ok(report)) = guard.as_ref().map(|g| g.report().build()) else {
                eprintln!("cpu profile: could not build the report");
                continue;
            };
            let out = dir.join(format!(
                "cpu.{}.{n}.{}.folded",
                std::process::id(),
                if name.is_empty() { "dump" } else { name }
            ));
            n += 1;
            let mut text = String::new();
            for (frames, count) in &report.data {
                let mut line = frames.thread_name.clone();
                // Innermost first: drop the sampler's own frames (the signal handler and the
                // trampoline below it) so the first frame is the code that was interrupted.
                let names: Vec<String> = frames
                    .frames
                    .iter()
                    .flat_map(|symbols| symbols.iter().map(pprof::Symbol::name))
                    .collect();
                let skip = names
                    .iter()
                    .rposition(|n| n.contains("perf_signal_handler"))
                    .map_or(0, |i| i + 1);
                let skip =
                    skip + usize::from(names.get(skip).is_some_and(|n| n.contains("restore_rt")));
                for name in names[skip.min(names.len())..].iter().rev() {
                    line.push(';');
                    line.push_str(name);
                }
                {
                    use std::fmt::Write as _;
                    let _ = writeln!(text, "{line} {count}");
                }
            }
            let r = std::fs::File::create(&out).and_then(|mut f| f.write_all(text.as_bytes()));
            eprintln!("cpu profile {}: {r:?}", out.display());
        }
    });
}

fn main() {
    #[cfg(feature = "heap-profile")]
    start_heap_dump_watcher();
    #[cfg(all(feature = "cpu-profile", unix))]
    start_cpu_profile_watcher();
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
