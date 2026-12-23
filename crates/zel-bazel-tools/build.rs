//! Generates tables of every file under `resources/` (the embedded `@bazel_tools` repository,
//! synced from Bazel's `//tools`) and `builtins/` (`@_builtins`, from `builtins_bzl`) as
//! `include_bytes!` entries. See `scripts/sync_bazel_tools.sh`.
use std::fmt::Write as _;
use std::{fs, io::Write, path::Path};

fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut ents: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    ents.sort();
    for p in ents {
        if p.is_dir() {
            walk(&p, root, out);
        } else {
            out.push(
                p.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
    }
}

fn table(out: &mut String, name: &str, root: &Path, prebuilt: Option<&Path>) {
    let mut files = Vec::new();
    if root.exists() {
        walk(root, root, &mut files);
    }
    let _ = writeln!(out, "pub static {name}: &[(&str, &[u8])] = &[");
    for f in &files {
        let abs = root.join(f);
        let _ = writeln!(
            out,
            "    ({:?}, include_bytes!({:?})),",
            f,
            abs.to_string_lossy()
        );
    }
    if let Some(prebuilt) = prebuilt {
        println!("cargo:rerun-if-changed={}", prebuilt.display());
        for (arch, rust_arch) in [("windows-x86_64", "x86_64"), ("windows-arm64", "aarch64")] {
            for (dir, name) in [
                ("launcher", "launcher.exe"),
                ("launcher", "launcher_maker.exe"),
                ("def_parser", "def_parser.exe"),
            ] {
                let path = prebuilt.join(arch).join(name);
                let _ = writeln!(
                    out,
                    "    ({:?}, include_bytes!({:?})),",
                    format!("tools/{dir}/{arch}/{name}"),
                    path.to_string_lossy()
                );
                let _ =
                    write!(out,
                    "    #[cfg(target_arch = {rust_arch:?})]\n    ({:?}, include_bytes!({:?})),\n",
                    format!("tools/{dir}/{name}"),
                    path.to_string_lossy()
                );
            }
            // The Windows-native test wrapper and XML writer (`//tools/test:test_wrapper` and
            // `:xml_writer` on Windows), shipped prebuilt in Bazel's `embedded_tools/tools/test`.
            for name in ["tw.exe", "xml.exe"] {
                let path = prebuilt.join(arch).join(name);
                let _ = writeln!(
                    out,
                    "    ({:?}, include_bytes!({:?})),",
                    format!("tools/test/{arch}/{name}"),
                    path.to_string_lossy()
                );
                let _ =
                    write!(out,
                    "    #[cfg(target_arch = {rust_arch:?})]\n    ({:?}, include_bytes!({:?})),\n",
                    format!("tools/test/{name}"),
                    path.to_string_lossy()
                );
            }
        }
    }
    out.push_str("];\n");
}

fn main() {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rerun-if-changed=resources");
    println!("cargo:rerun-if-changed=builtins");
    let mut out = String::new();
    table(
        &mut out,
        "FILES",
        &Path::new(&manifest).join("resources"),
        Some(&Path::new(&manifest).join("prebuilt")),
    );
    table(
        &mut out,
        "BUILTINS",
        &Path::new(&manifest).join("builtins"),
        None,
    );
    let dest = Path::new(&std::env::var("OUT_DIR").unwrap()).join("files.rs");
    fs::File::create(dest)
        .unwrap()
        .write_all(out.as_bytes())
        .unwrap();
}
