//! `process-wrapper` as a standalone executable (port of `src/main/tools/process-wrapper.cc`).

fn main() {
    let argv: Vec<String> = std::env::args_os()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    zel_sandbox::process_wrapper::main_entry(&argv);
}
