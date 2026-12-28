//! Benchmarks for package loading: BUILD evaluation, native rule instantiation, globbing and
//! `.bzl` macro expansion over an in-memory filesystem.
//!
//! Run with `cargo bench -p zel-packages --bench load`.

use criterion::{criterion_group, criterion_main, Criterion};
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};
use zel_cmdline::PackageIdentifier;
use zel_packages::{LoaderConfig, PackageLoader, SimpleRepoResolver};
use zel_vfs::{FileSystem, InMemoryFileSystem, PathFragment};

fn write(fs: &InMemoryFileSystem, root: &PathFragment, rel: &str, content: &str) {
    let p = root.get_relative_str(rel);
    if let Some(parent) = p.parent_directory() {
        fs.create_directory_and_parents(&parent).unwrap();
    }
    fs.write_file(&p, content.as_bytes()).unwrap();
}

fn loader(files: &[(String, String)]) -> Arc<PackageLoader> {
    let fs = Arc::new(InMemoryFileSystem::default());
    let root = PathFragment::create("/ws");
    for (rel, content) in files {
        write(&fs, &root, rel, content);
    }
    PackageLoader::new(LoaderConfig::new(
        Arc::clone(&fs) as Arc<dyn FileSystem>,
        Arc::new(SimpleRepoResolver::new(root)),
    ))
}

fn bench_load(c: &mut Criterion, name: &str, files: &[(String, String)], pkg: &str) {
    let loader = loader(files);
    let id = PackageIdentifier::create_in_main_repo(pkg).unwrap();
    // Sanity check once so a broken fixture fails loudly instead of benchmarking an error path.
    let loaded = loader.load_package_uncached(&id).unwrap();
    assert!(!loaded.contains_errors, "{:?}", loaded.events);
    c.bench_function(name, |b| {
        // Evaluated modules form cycles that only the cycle collector reclaims, so collect after
        // each iteration, outside the timed region.
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let start = Instant::now();
                drop(black_box(
                    loader.load_package_uncached(black_box(&id)).unwrap(),
                ));
                total += start.elapsed();
                zel_starlark::gc::collect_unreachable_modules();
            }
            total
        })
    });
}

fn load(c: &mut Criterion) {
    let genrules: String = (0..200)
        .map(|i| {
            format!(
                "genrule(name = \"g{i}\", srcs = [\"in{i}.txt\"], outs = [\"out{i}.txt\"], cmd = \"cp $< $@\")\n"
            )
        })
        .collect();
    let mut files = vec![("pkg/BUILD".to_string(), genrules)];
    for i in 0..200 {
        files.push((format!("pkg/in{i}.txt"), String::new()));
    }
    bench_load(c, "package_load/200_genrules", &files, "pkg");

    let mut files = vec![(
        "globs/BUILD".to_string(),
        "filegroup(name = \"all\", srcs = glob([\"**/*.txt\"], exclude = [\"**/skip_*\"]))\n"
            .to_string(),
    )];
    for d in 0..20 {
        for f in 0..20 {
            let name = if f % 5 == 0 { "skip_" } else { "f" };
            files.push((format!("globs/d{d}/{name}{f}.txt"), String::new()));
        }
    }
    bench_load(c, "package_load/glob_400_files", &files, "globs");

    let files = vec![
        (
            "macros/defs.bzl".to_string(),
            "def pair(name, **kw):\n    native.genrule(name = name + \"_a\", outs = [name + \"_a.txt\"], cmd = \"echo a > $@\", **kw)\n    native.genrule(name = name + \"_b\", outs = [name + \"_b.txt\"], srcs = [\":\" + name + \"_a\"], cmd = \"cp $< $@\", **kw)\n"
                .to_string(),
        ),
        (
            "macros/BUILD".to_string(),
            format!(
                "load(\":defs.bzl\", \"pair\")\n{}",
                (0..100)
                    .map(|i| format!("pair(name = \"m{i}\")\n"))
                    .collect::<String>()
            ),
        ),
    ];
    bench_load(c, "package_load/100_macro_calls", &files, "macros");
}

/// What `//dir/...` in query paid per package: copying every target just to read its label.
fn expand_labels(c: &mut Criterion) {
    let genrules: String = (0..2000)
        .map(|i| {
            format!(
                "genrule(name = \"g{i}\", srcs = [\"a{i}.txt\", \"b{i}.txt\"], outs = [\"o{i}.txt\"], cmd = \"cp $< $@\")\n"
            )
        })
        .collect();
    let files = vec![("big/BUILD".to_string(), genrules)];
    let loader = loader(&files);
    let pkg = loader
        .load_package_uncached(&PackageIdentifier::create_in_main_repo("big").unwrap())
        .unwrap();
    c.bench_function("expand/2000_rules_labels_clone", |b| {
        b.iter(|| {
            black_box(
                zel_packages::PatternResolver::rules_or_all(black_box(&pkg), false)
                    .iter()
                    .map(|t| t.label().clone())
                    .collect::<Vec<_>>(),
            )
        })
    });
    c.bench_function("expand/2000_rules_labels_iter", |b| {
        b.iter(|| {
            black_box(
                zel_packages::PatternResolver::rules_or_all_iter(black_box(&pkg), false)
                    .map(|t| t.label().clone())
                    .collect::<Vec<_>>(),
            )
        })
    });
}

criterion_group!(benches, load, expand_labels);
criterion_main!(benches);
