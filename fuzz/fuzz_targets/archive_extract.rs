//! Extracts attacker-controlled archives (every supported format) and checks that nothing
//! is written outside the destination directory (path traversal / symlink escape).
#![no_main]

use libfuzzer_sys::fuzz_target;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use zel_bzlmod::archive::{extract, ExtractOptions};

const TYPES: &[&str] = &[
    "zip", "tar", "tar.gz", "gz", "tar.xz", "xz", "tar.zst", "zst", "tar.bz2", "bz2", "ar", "7z",
];

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fuzz_target!(|data: &[u8]| {
    let Some((&sel, body)) = data.split_first() else {
        return;
    };
    let ty = TYPES[sel as usize % TYPES.len()];
    let base: PathBuf = std::env::temp_dir().join(format!(
        "zel-fuzz-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let dest = base.join("out");
    let archive = base.join(format!("input.{ty}"));
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(&archive, body).unwrap();

    let opts = ExtractOptions {
        allow_absolute: false,
        ..ExtractOptions::default()
    };
    let _ = extract(&archive, &dest, &opts);

    // Nothing may appear next to `out/` besides the input we wrote ourselves.
    for entry in std::fs::read_dir(&base).unwrap().flatten() {
        let name = entry.file_name();
        assert!(
            name == "out" || name == archive.file_name().unwrap(),
            "extraction escaped destination: {:?}",
            entry.path()
        );
    }
    let _ = std::fs::remove_dir_all(&base);
});
