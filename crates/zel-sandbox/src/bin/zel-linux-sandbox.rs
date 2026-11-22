//! `linux-sandbox` standalone executable (`src/main/tools/linux-sandbox.cc`).

fn main() {
    let argv: Vec<String> = std::env::args_os()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    zel_sandbox::linux_sandbox::main_entry(&argv);
}
