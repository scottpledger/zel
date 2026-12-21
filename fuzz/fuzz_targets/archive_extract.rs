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
    // root/ holds the archive; the destination is root/a/b/out so that `..` escapes of up to
    // three levels still land inside `root` where they can be detected.
    let root: PathBuf = std::env::temp_dir().join(format!(
        "zel-fuzz-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let dest = root.join("a").join("b").join("out");
    let archive = root.join(format!("input.{ty}"));
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(&archive, body).unwrap();
    let archive_before = std::fs::read(&archive).unwrap();

    let opts = ExtractOptions {
        allow_absolute: false,
        ..ExtractOptions::default()
    };
    let _ = extract(&archive, &dest, &opts);

    // Everything outside `dest` must be exactly what we created.
    let allowed = [
        root.clone(),
        root.join("a"),
        root.join("a").join("b"),
        dest.clone(),
        archive.clone(),
    ];
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path == dest {
                continue; // contents of `out/` are the legitimate output
            }
            assert!(
                allowed.contains(&path),
                "extraction escaped destination: {path:?}"
            );
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                stack.push(path);
            }
        }
    }
    // An escape that overwrote the input archive itself is also a violation.
    assert_eq!(
        std::fs::read(&archive).ok().as_deref(),
        Some(archive_before.as_slice()),
        "extraction modified the input archive"
    );
    let _ = std::fs::remove_dir_all(&root);
});
