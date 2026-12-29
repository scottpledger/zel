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

    // Many patterns over a tree with `.bazelignore` and `REPO.bazel`: each pattern used to walk
    // the tree again and re-read both files for every directory visited.
    let globs: String = (0..8)
        .map(|i| {
            format!(
                "filegroup(name = \"g{i}\", srcs = glob([\"**/*.{}\"]))\n",
                ["txt", "h", "c", "cc", "py", "md", "json", "bzl"][i]
            )
        })
        .collect();
    let mut files = vec![
        ("globs8/BUILD".to_string(), globs),
        (
            ".bazelignore".to_string(),
            "ignored_a\nignored_b\n".to_string(),
        ),
        (
            "REPO.bazel".to_string(),
            "ignore_directories([\"**/node_modules\"])\n".to_string(),
        ),
    ];
    for d in 0..40 {
        for sub in 0..10 {
            files.push((format!("globs8/d{d}/s{sub}/f.txt"), String::new()));
            files.push((format!("globs8/d{d}/s{sub}/f.h"), String::new()));
        }
    }
    bench_load(c, "package_load/glob_8_patterns_400_dirs", &files, "globs8");

    // Warm loads of a package that loads a deep `.bzl` closure: each cached `load()` used to
    // stat every observed file of its whole transitive set.
    let mut files = vec![(
        "chain/BUILD".to_string(),
        "load(\":m0.bzl\", \"f0\")\nf0(name = \"t\")\n".to_string(),
    )];
    for i in 0..60 {
        let body = if i == 59 {
            format!("def f{i}(name):\n    native.filegroup(name = name)\n")
        } else {
            format!(
                "load(\":m{n}.bzl\", \"f{n}\")\ndef f{i}(name):\n    f{n}(name = name)\n",
                n = i + 1
            )
        };
        files.push((format!("chain/m{i}.bzl"), body));
    }
    bench_load(c, "package_load/warm_60_deep_bzl_chain", &files, "chain");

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

/// Cold start: every module is evaluated for the first time, so a memo cleared on each new
/// module is rebuilt over the whole closure again and again.
fn cold_bzl_closure(c: &mut Criterion) {
    let mut files = vec![(
        "cold/BUILD".to_string(),
        (0..200)
            .map(|i| format!("load(\":m{i}.bzl\", \"v{i}\")\n"))
            .collect::<String>(),
    )];
    for i in 0..200 {
        let body = if i == 0 {
            "v0 = 0\n".to_string()
        } else {
            format!(
                "load(\":m{p}.bzl\", \"v{p}\")\nv{i} = v{p} + 1\n",
                p = i - 1
            )
        };
        files.push((format!("cold/m{i}.bzl"), body));
    }
    let id = PackageIdentifier::create_in_main_repo("cold").unwrap();
    c.bench_function("package_load/cold_200_bzl_chain", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let loader = loader(&files);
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

criterion_group!(benches, load, cold_bzl_closure, expand_labels);
criterion_main!(benches);
