//! Tests of the file/package/action node functions, diff awareness and the executor.

use super::*;
use crate::diff::{DiffAwareness, ExplicitDiffAwareness, ModifiedFileSet, StatDiffAwareness};
use crate::executor::*;
use std::collections::HashMap;
use std::sync::Mutex;
use zel_packages::{LoaderConfig, PackageLoader, SimpleRepoResolver};
use zel_vfs::{InMemoryFileSystem, LocalFileSystem};

fn mem_world(files: &[(&str, &str)]) -> (Arc<InMemoryFileSystem>, PathFragment) {
    let fs = Arc::new(InMemoryFileSystem::default());
    let ws = PathFragment::create("/workspace");
    fs.create_directory_and_parents(&ws).unwrap();
    for (p, c) in files {
        let path = ws.get_relative_str(p);
        fs.create_directory_and_parents(&path.parent_directory().unwrap())
            .unwrap();
        fs.write_file(&path, c.as_bytes()).unwrap();
    }
    (fs, ws)
}

fn pkg(name: &str) -> PackageIdentifier {
    PackageIdentifier::create_in_main_repo(name).unwrap()
}

fn rooted(ws: &PathFragment, rel: &str) -> RootedPath {
    RootedPath::to_rooted_path(ws.clone(), PathFragment::create(rel)).unwrap()
}

fn tmpdir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("zel-sky-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn old_style_evaluator(
    fs: &Arc<InMemoryFileSystem>,
    ws: &PathFragment,
) -> InMemoryMemoizingEvaluator {
    let mut evaluator = InMemoryMemoizingEvaluator::new();
    let dynfs = Arc::clone(fs) as Arc<dyn FileSystem>;
    evaluator
        .register_function(
            SkyFunctionName::FILE_STATE,
            Arc::new(FileStateFunction::new(Arc::clone(&dynfs))),
        )
        .register_function(
            SkyFunctionName::DIRECTORY_LISTING_STATE,
            Arc::new(DirectoryListingStateFunction::new(Arc::clone(&dynfs))),
        )
        .register_function(
            SkyFunctionName::PACKAGE_LOOKUP,
            Arc::new(PackageLookupFunction {
                workspace_root: ws.clone(),
                repo_resolver: Default::default(),
                fs: Arc::clone(&dynfs),
                deleted_packages: Default::default(),
            }),
        )
        .register_function(
            SkyFunctionName::PACKAGE,
            Arc::new(PackageFunction::new(dynfs)),
        );
    evaluator
}

const BUILD_V1: &str = r#"
filegroup(
    name = "lib",
    srcs = ["lib.sh"],
)
filegroup(
    name = "bin",
    srcs = ["main.sh", ":lib"],
)
"#;

#[test]
fn package_loading_and_invalidation() {
    let (fs, ws) = mem_world(&[("foo/BUILD", BUILD_V1)]);
    let evaluator = old_style_evaluator(&fs, &ws);
    let pkg_key = SkyKey::Package(pkg("foo"));
    let res = evaluator.evaluate(std::slice::from_ref(&pkg_key));
    assert!(!res.has_error(), "{:?}", res.errors);
    let pkg_val = res.get::<PackageValue>(&pkg_key).unwrap();
    assert_eq!(pkg_val.targets.len(), 2);
    assert_eq!(pkg_val.targets["bin"].rule_class, "filegroup");
    assert_eq!(
        pkg_val.targets["bin"].srcs,
        vec!["//foo:main.sh", "//foo:lib"]
    );

    // Modify the BUILD file; the recorded dependency (found through the recording file system)
    // is invalidated. No manual knowledge of which key to dirty is needed beyond the file path.
    fs.write_file(
        &ws.get_relative_str("foo/BUILD"),
        br#"filegroup(name = "new_bin", srcs = ["main.sh"])"#,
    )
    .unwrap();
    evaluator.invalidate(&[SkyKey::FileState(rooted(&ws, "foo/BUILD"))]);
    let res2 = evaluator.evaluate(std::slice::from_ref(&pkg_key));
    let pkg_val2 = res2.get::<PackageValue>(&pkg_key).unwrap();
    assert_eq!(pkg_val2.targets.len(), 1);
    assert!(pkg_val2.targets.contains_key("new_bin"));
}

#[test]
fn package_depends_on_every_file_it_reads_not_just_the_build_file() {
    let (fs, ws) = mem_world(&[
        (
            "app/BUILD",
            r#"
load(":defs.bzl", "mk")
mk("generated")
filegroup(name = "all_txt", srcs = glob(["*.txt"]))
"#,
        ),
        (
            "app/defs.bzl",
            "def mk(name):\n    native.filegroup(name = name, srcs = [])\n",
        ),
        ("app/a.txt", "a"),
    ]);
    let evaluator = old_style_evaluator(&fs, &ws);
    let k = SkyKey::Package(pkg("app"));
    let r = evaluator.evaluate(std::slice::from_ref(&k));
    assert!(!r.has_error(), "{:?}", r.errors);
    let deps = evaluator.direct_deps(&k);
    let dep_strs: Vec<String> = deps.iter().map(std::string::ToString::to_string).collect();
    assert!(
        dep_strs.iter().any(|d| d.contains("defs.bzl")),
        "bzl file is a dependency: {dep_strs:?}"
    );
    assert!(
        dep_strs
            .iter()
            .any(|d| d.starts_with("DIRECTORY_LISTING_STATE") && d.contains("/workspace/app")),
        "glob'd directory is a dependency: {dep_strs:?}"
    );
    let v = r.get::<PackageValue>(&k).unwrap();
    assert!(v.targets.contains_key("generated"));
    assert_eq!(v.targets["all_txt"].srcs.len(), 1);

    // 1) A new file matching the glob: only the directory listing changes.
    fs.write_file(&ws.get_relative_str("app/b.txt"), b"b")
        .unwrap();
    let diff = StatDiffAwareness { threads: 2 }.get_diff(&evaluator, fs.as_ref());
    let ModifiedFileSet::Keys(keys) = &diff else {
        panic!("expected a diff, got {diff:?}")
    };
    assert!(
        keys.iter()
            .any(|k| matches!(k, SkyKey::DirectoryListingState(_))),
        "{keys:?}"
    );
    evaluator.invalidate(keys);
    let r2 = evaluator.evaluate(std::slice::from_ref(&k));
    assert_eq!(
        r2.get::<PackageValue>(&k).unwrap().targets["all_txt"]
            .srcs
            .len(),
        2
    );

    // 2) Editing the loaded .bzl file changes the package.
    fs.write_file(
        &ws.get_relative_str("app/defs.bzl"),
        b"def mk(name):\n    native.filegroup(name = name + \"_v2\", srcs = [])\n",
    )
    .unwrap();
    evaluator.invalidate(&[SkyKey::FileState(
        recording_fs::rooted(&ws.get_relative_str("app/defs.bzl")).unwrap(),
    )]);
    let r3 = evaluator.evaluate(std::slice::from_ref(&k));
    let v3 = r3.get::<PackageValue>(&k).unwrap();
    assert!(v3.targets.contains_key("generated_v2") && !v3.targets.contains_key("generated"));
}

#[test]
fn touching_a_file_without_changing_it_is_pruned() {
    let (fs, ws) = mem_world(&[("p/BUILD", BUILD_V1)]);
    let evaluator = old_style_evaluator(&fs, &ws);
    let k = SkyKey::Package(pkg("p"));
    evaluator.evaluate(std::slice::from_ref(&k));
    // Same bytes rewritten: FILE_STATE is rebuilt but equal => PACKAGE only verified.
    fs.write_file(&ws.get_relative_str("p/BUILD"), BUILD_V1.as_bytes())
        .unwrap();
    evaluator.invalidate(&[SkyKey::FileState(
        recording_fs::rooted(&ws.get_relative_str("p/BUILD")).unwrap(),
    )]);
    let r = evaluator.evaluate(std::slice::from_ref(&k));
    assert!(
        r.stats
            .evaluated
            .iter()
            .all(|k| matches!(k, SkyKey::FileState(_))),
        "{:?}",
        r.stats.evaluated
    );
    assert!(r.stats.cleaned.contains(&k));
}

#[test]
fn graph_stats_split_dirtied_built_and_cleaned_nodes() {
    let (fs, ws) = mem_world(&[("p/BUILD", BUILD_V1)]);
    let evaluator = old_style_evaluator(&fs, &ws);
    let k = SkyKey::Package(pkg("p"));
    evaluator.evaluate(std::slice::from_ref(&k));
    // First command: everything was built, nothing was cleaned.
    let first = evaluator.graph_stats();
    assert!(first.built.values().sum::<i64>() > 0);
    assert!(first.cleaned.is_empty(), "{:?}", first.cleaned);
    // Rewriting identical bytes dirties FILE_STATE and PACKAGE; PACKAGE is only verified.
    fs.write_file(&ws.get_relative_str("p/BUILD"), BUILD_V1.as_bytes())
        .unwrap();
    let nd = evaluator.invalidate(&[SkyKey::FileState(rooted(&ws, "p/BUILD"))]);
    assert!(nd >= 2, "invalidate returned {nd}");
    evaluator.evaluate(std::slice::from_ref(&k));
    let second = evaluator.graph_stats();
    assert!(
        second.dirtied.values().sum::<i64>() >= 2,
        "{:?}",
        second.dirtied
    );
    assert!(second.built.is_empty(), "{:?}", second.built);
    assert!(
        second.cleaned.values().sum::<i64>() >= 2,
        "{:?}",
        second.cleaned
    );
    // The dirtied counts are consumed by the call.
    assert!(evaluator.graph_stats().dirtied.is_empty());
    // A new command starts from zero evaluation counts.
    evaluator.invalidate(&[SkyKey::FileState(rooted(&ws, "p/BUILD"))]);
    evaluator.evaluate(std::slice::from_ref(&k));
    evaluator.reset_run_stats();
    let third = evaluator.graph_stats();
    assert!(third.evaluated.is_empty() && third.cleaned.is_empty());
    assert!(!third.dirtied.is_empty());
}

#[test]
fn missing_package_is_an_error_and_recovers_when_created() {
    let (fs, ws) = mem_world(&[("other/BUILD", "")]);
    let evaluator = old_style_evaluator(&fs, &ws);
    let k = SkyKey::Package(pkg("nope"));
    let r = evaluator.evaluate(std::slice::from_ref(&k));
    assert!(
        r.errors[&k].message.contains("no such package 'nope'"),
        "{:?}",
        r.errors
    );
    fs.create_directory_and_parents(&ws.get_relative_str("nope"))
        .unwrap();
    fs.write_file(&ws.get_relative_str("nope/BUILD"), BUILD_V1.as_bytes())
        .unwrap();
    // The lookup recorded the *absence* of BUILD / BUILD.bazel as FILE_STATE deps.
    evaluator.invalidate(&[SkyKey::FileState(rooted(&ws, "nope/BUILD"))]);
    let r = evaluator.evaluate(std::slice::from_ref(&k));
    assert!(r.get::<PackageValue>(&k).is_some(), "{:?}", r.errors);
}

// ---------------------------------------------------------------------------- diff awareness

#[test]
fn stat_diff_detects_modification_deletion_creation_on_a_real_file_system() {
    let dir = tmpdir("statdiff");
    let ws = PathFragment::create(dir.to_str().unwrap());
    std::fs::write(dir.join("a.txt"), "one").unwrap();
    std::fs::write(dir.join("gone.txt"), "x").unwrap();
    std::fs::create_dir_all(dir.join("d")).unwrap();
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
    let mut e = InMemoryMemoizingEvaluator::new();
    e.register_function(
        SkyFunctionName::FILE_STATE,
        Arc::new(FileStateFunction::new(Arc::clone(&fs))),
    );
    e.register_function(
        SkyFunctionName::DIRECTORY_LISTING_STATE,
        Arc::new(DirectoryListingStateFunction::new(Arc::clone(&fs))),
    );
    let keys: Vec<SkyKey> = ["a.txt", "gone.txt", "absent.txt"]
        .iter()
        .map(|f| SkyKey::FileState(rooted(&ws, f)))
        .collect();
    let dirk = SkyKey::DirectoryListingState(rooted(&ws, "d"));
    let mut roots = keys.clone();
    roots.push(dirk.clone());
    assert!(!e.evaluate(&roots).has_error());

    let sd = StatDiffAwareness { threads: 3 };
    // Back-date mtimes so that none of the files is "racy".
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for f in ["a.txt", "gone.txt"] {
        std::fs::File::options()
            .write(true)
            .open(dir.join(f))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    e.invalidate(&keys[..2]);
    e.evaluate(&roots);
    assert_eq!(
        sd.get_diff(&e, fs.as_ref()),
        ModifiedFileSet::Nothing,
        "nothing changed since the last evaluation"
    );

    std::fs::write(dir.join("a.txt"), "two-longer").unwrap(); // size change
    std::fs::remove_file(dir.join("gone.txt")).unwrap();
    std::fs::write(dir.join("absent.txt"), "now exists").unwrap();
    std::fs::write(dir.join("d").join("new"), "n").unwrap();
    let ModifiedFileSet::Keys(dirty) = sd.get_diff(&e, fs.as_ref()) else {
        panic!("expected changes")
    };
    for k in &roots {
        assert!(dirty.contains(k), "{k} should be reported dirty: {dirty:?}");
    }
    crate::diff::apply_diff(&e, &ModifiedFileSet::Keys(dirty));
    let r = e.evaluate(&roots);
    assert!(matches!(
        r.get::<FileStateValue>(&keys[0]),
        Some(FileStateValue::RegularFile { size: 10, .. })
    ));
    assert_eq!(
        r.get::<FileStateValue>(&keys[1]),
        Some(&FileStateValue::NonExistent)
    );
    assert!(matches!(
        r.get::<FileStateValue>(&keys[2]),
        Some(FileStateValue::RegularFile { .. })
    ));
    assert_eq!(
        r.get::<DirectoryListingStateValue>(&dirk)
            .unwrap()
            .entries
            .len(),
        1
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn racy_files_are_always_rechecked_but_pruned() {
    let dir = tmpdir("racy");
    let ws = PathFragment::create(dir.to_str().unwrap());
    std::fs::write(dir.join("f"), "same-size-1").unwrap();
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
    let mut e = InMemoryMemoizingEvaluator::new();
    e.register_function(
        SkyFunctionName::FILE_STATE,
        Arc::new(FileStateFunction::new(Arc::clone(&fs))),
    );
    let k = SkyKey::FileState(rooted(&ws, "f"));
    e.evaluate(std::slice::from_ref(&k));
    // The file was just written => within the racy window => reported even though stat matches.
    let sd = StatDiffAwareness { threads: 1 };
    let ModifiedFileSet::Keys(d) = sd.get_diff(&e, fs.as_ref()) else {
        panic!("racy file must be reported")
    };
    assert_eq!(d, vec![k.clone()]);
    // Same-size rewrite within the same millisecond is caught by the digest recheck.
    std::fs::write(dir.join("f"), "same-size-2").unwrap();
    crate::diff::apply_diff(&e, &ModifiedFileSet::Keys(d));
    let r = e.evaluate(std::slice::from_ref(&k));
    let FileStateValue::RegularFile { digest, .. } = r.get::<FileStateValue>(&k).unwrap() else {
        panic!()
    };
    assert_eq!(*digest, fs.get_digest(&ws.get_relative_str("f")).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn explicit_diff_awareness_maps_paths_to_keys() {
    let (fs, ws) = mem_world(&[("d/f", "x"), ("d/g", "y")]);
    let dynfs: Arc<dyn FileSystem> = fs.clone();
    let mut e = InMemoryMemoizingEvaluator::new();
    e.register_function(
        SkyFunctionName::FILE_STATE,
        Arc::new(FileStateFunction::new(Arc::clone(&dynfs))),
    );
    e.register_function(
        SkyFunctionName::DIRECTORY_LISTING_STATE,
        Arc::new(DirectoryListingStateFunction::new(dynfs)),
    );
    let f = SkyKey::FileState(rooted(&ws, "d/f"));
    let g = SkyKey::FileState(rooted(&ws, "d/g"));
    let dir = SkyKey::DirectoryListingState(rooted(&ws, "d"));
    e.evaluate(&[f.clone(), g.clone(), dir.clone()]);
    let ex = ExplicitDiffAwareness::new();
    assert_eq!(ex.get_diff(&e, fs.as_ref()), ModifiedFileSet::Nothing);
    ex.notify_modified(ws.get_relative_str("d/f"));
    let ModifiedFileSet::Keys(k) = ex.get_diff(&e, fs.as_ref()) else {
        panic!()
    };
    assert!(
        k.contains(&f) && k.contains(&dir) && !k.contains(&g),
        "{k:?}"
    );
    assert_eq!(
        ex.get_diff(&e, fs.as_ref()),
        ModifiedFileSet::Nothing,
        "pending diff is consumed"
    );
}

// ---------------------------------------------------------------------------- executor

fn local_exec(dir: &std::path::Path) -> (Arc<SkyframeExecutor>, PathFragment) {
    let ws = PathFragment::create(dir.to_str().unwrap());
    let raw: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
    (SkyframeExecutor::new(raw, ws.clone()), ws)
}

fn loader_for(exec: &Arc<SkyframeExecutor>, ws: &PathFragment) -> Arc<PackageLoader> {
    let mut cfg = LoaderConfig::new(
        exec.recording_fs(),
        Arc::new(SimpleRepoResolver::new(ws.clone())),
    );
    cfg.package_cache = Some(exec.package_cache());
    PackageLoader::new(cfg)
}

#[test]
fn prefetch_loads_a_batch_once_and_later_loads_hit_the_graph() {
    let dir = tmpdir("prefetch");
    let names = ["a", "b", "c", "d"];
    for p in names {
        std::fs::create_dir_all(dir.join(p)).unwrap();
        std::fs::write(
            dir.join(p).join("BUILD"),
            format!("filegroup(name = \"{p}\", srcs = [])\n"),
        )
        .unwrap();
    }
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for p in names {
        std::fs::File::options()
            .write(true)
            .open(dir.join(p).join("BUILD"))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let (exec, ws) = local_exec(&dir);
    exec.sync("opts-v1");
    let loader = loader_for(&exec, &ws);
    let ids: Vec<_> = names.iter().map(|p| pkg(p)).collect();
    loader.prefetch_packages(&ids);
    assert_eq!(
        exec.package_loads(),
        4,
        "one load per package, in one batch"
    );
    for id in &ids {
        assert!(loader.load_package(id).is_ok());
    }
    assert_eq!(
        exec.package_loads(),
        4,
        "later loads reuse the prefetched nodes"
    );
    // A missing package is an error for its own `load_package`, not for the prefetch.
    let loader2 = loader_for(&exec, &ws);
    loader2.prefetch_packages(&[pkg("a"), pkg("missing")]);
    assert!(loader2.load_package(&pkg("missing")).is_err());
    assert!(loader2.load_package(&pkg("a")).is_ok());
}

#[test]
fn packages_are_cached_across_commands_and_invalidated_by_file_changes() {
    let dir = tmpdir("exec");
    for p in ["a", "b"] {
        std::fs::create_dir_all(dir.join(p)).unwrap();
        std::fs::write(
            dir.join(p).join("BUILD"),
            format!("filegroup(name = \"{p}\", srcs = [])\n"),
        )
        .unwrap();
    }
    // Make BUILD files non-racy.
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for p in ["a", "b"] {
        std::fs::File::options()
            .write(true)
            .open(dir.join(p).join("BUILD"))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let (exec, ws) = local_exec(&dir);

    // Command 1.
    let r = exec.sync("opts-v1");
    assert_eq!(r.dirtied_nodes, 0);
    let l1 = loader_for(&exec, &ws);
    let a1 = l1.load_package(&pkg("a")).unwrap();
    l1.load_package(&pkg("b")).unwrap();
    assert!(a1.targets.contains_key("a"));
    assert_eq!(exec.package_loads(), 2);
    assert_eq!(exec.take_successful_package_loads(), 2);
    assert_eq!(
        exec.take_successful_package_loads(),
        0,
        "reading clears the count"
    );

    // Command 2 (fresh loader, like a new command): nothing changed => zero loads.
    let r = exec.sync("opts-v1");
    assert_eq!((r.modified_keys, r.dirtied_nodes), (0, 0), "{r:?}");
    let l2 = loader_for(&exec, &ws);
    l2.load_package(&pkg("a")).unwrap();
    l2.load_package(&pkg("b")).unwrap();
    assert_eq!(exec.package_loads(), 2, "served from the graph");
    assert_eq!(
        exec.take_successful_package_loads(),
        0,
        "nothing was reloaded"
    );

    // Edit one BUILD file (size changes), run command 3: only that package is reloaded.
    std::fs::write(
        dir.join("a").join("BUILD"),
        "filegroup(name = \"a\", srcs = [])\nfilegroup(name = \"a2\", srcs = [])\n",
    )
    .unwrap();
    let r = exec.sync("opts-v1");
    assert!(r.modified_keys >= 1 && r.dirtied_nodes >= 2, "{r:?}");
    let l3 = loader_for(&exec, &ws);
    let a3 = l3.load_package(&pkg("a")).unwrap();
    l3.load_package(&pkg("b")).unwrap();
    assert!(a3.targets.contains_key("a2"));
    assert_eq!(exec.package_loads(), 3, "only package a reloaded");
    assert_eq!(exec.take_successful_package_loads(), 1);

    // Deleting the BUILD file turns the package into an error; restoring it recovers.
    std::fs::remove_file(dir.join("b").join("BUILD")).unwrap();
    exec.sync("opts-v1");
    let l4 = loader_for(&exec, &ws);
    let e = l4.load_package(&pkg("b")).unwrap_err();
    assert!(e.message.contains("no such package 'b'"), "{}", e.message);
    std::fs::write(
        dir.join("b").join("BUILD"),
        "filegroup(name = \"b\", srcs = [])\n",
    )
    .unwrap();
    exec.sync("opts-v1");
    assert!(loader_for(&exec, &ws).load_package(&pkg("b")).is_ok());

    // Changing the loading options rebuilds every package, but equal results are pruned.
    let before = exec.package_loads();
    let r = exec.sync("opts-v2");
    assert!(r.loading_options_changed);
    let l5 = loader_for(&exec, &ws);
    l5.load_package(&pkg("a")).unwrap();
    l5.load_package(&pkg("b")).unwrap();
    assert_eq!(exec.package_loads(), before + 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lazy_package_pieces_are_cached_and_invalidated_by_file_changes() {
    let build = r#"
load(":m.bzl", "make")
make(name = "wanted")
make(name = "unused", should_fail = True)
filegroup(name = "root", srcs = [":wanted_child"])
"#;
    let macro_source = r#"
def _impl(name, should_fail, visibility):
    if should_fail:
        fail("unrequested macro piece was expanded")
    native.filegroup(name = name + "_child", visibility = visibility)

make = macro(
    implementation = _impl,
    attrs = {"should_fail": attr.bool(default = False, configurable = False)},
)
"#;
    let (fs, ws) = mem_world(&[("BUILD", build), ("m.bzl", macro_source)]);
    let exec = SkyframeExecutor::new(fs.clone() as Arc<dyn FileSystem>, ws.clone());
    exec.sync("lazy-options");
    let loader = || {
        let mut config = LoaderConfig::new(
            exec.recording_fs(),
            Arc::new(SimpleRepoResolver::new(ws.clone())),
        );
        config.package_cache = Some(exec.package_cache());
        config.lazy_macro_expansion_packages = vec!["*".to_string()];
        PackageLoader::new(config)
    };

    let first = loader().load_package_for_target(&pkg(""), "root").unwrap();
    assert!(!first.contains_errors, "{:?}", first.events);
    assert!(first.targets.contains_key("wanted_child"));
    assert_eq!(exec.package_loads(), 1);

    let cached = loader().load_package_for_target(&pkg(""), "root").unwrap();
    assert!(!cached.contains_errors, "{:?}", cached.events);
    assert_eq!(exec.package_loads(), 1, "piece is served from Skyframe");

    fs.write_file(
        &ws.get_relative_str("BUILD"),
        build
            .replace(
                "make(name = \"wanted\")",
                "make(name = \"wanted\", should_fail = True)",
            )
            .as_bytes(),
    )
    .unwrap();
    exec.sync("lazy-options");
    let changed = loader().load_package_for_target(&pkg(""), "root").unwrap();
    assert!(changed.contains_errors);
    assert_eq!(
        exec.package_loads(),
        2,
        "edited BUILD invalidates the piece"
    );
}

#[test]
fn unchanged_bzl_file_is_not_reread_but_changed_bzl_invalidates_dependents_only() {
    let dir = tmpdir("exec-bzl");
    std::fs::create_dir_all(dir.join("x")).unwrap();
    std::fs::create_dir_all(dir.join("y")).unwrap();
    std::fs::write(dir.join("BUILD"), "").unwrap();
    std::fs::write(
        dir.join("defs.bzl"),
        "def mk(name):\n    native.filegroup(name = name, srcs = [])\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("x/BUILD"),
        "load(\"//:defs.bzl\", \"mk\")\nmk(\"x\")\n",
    )
    .unwrap();
    std::fs::write(dir.join("y/BUILD"), "filegroup(name = \"y\", srcs = [])\n").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for f in ["BUILD", "defs.bzl", "x/BUILD", "y/BUILD"] {
        std::fs::File::options()
            .write(true)
            .open(dir.join(f))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let (exec, ws) = local_exec(&dir);
    exec.sync("o");
    let l = loader_for(&exec, &ws);
    let px = l.load_package(&pkg("x")).unwrap();
    assert!(
        px.targets.contains_key("x"),
        "targets={:?} events={:?}",
        px.targets.keys().collect::<Vec<_>>(),
        px.events
    );
    l.load_package(&pkg("y")).unwrap();
    assert_eq!(exec.package_loads(), 2);
    std::fs::write(
        dir.join("defs.bzl"),
        "def mk(name):\n    native.filegroup(name = name + \"_new\", srcs = [])\n",
    )
    .unwrap();
    exec.sync("o");
    let l = loader_for(&exec, &ws);
    let x = l.load_package(&pkg("x")).unwrap();
    l.load_package(&pkg("y")).unwrap();
    assert!(
        x.targets.contains_key("x_new"),
        "{:?}",
        x.targets.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        exec.package_loads(),
        3,
        "only the package that loads defs.bzl is reloaded"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn discard_analysis_cache_removes_analysis_nodes_and_dirties_dependents() {
    struct Const;
    impl SkyFunction for Const {
        fn compute(
            &self,
            _k: &SkyKey,
            env: &mut Environment<'_>,
        ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
            let _ = env;
            Ok(Some(Arc::new(StringSkyValue("v".into()))))
        }
    }
    let (fs, ws) = mem_world(&[]);
    let mut exec = SkyframeExecutor::new(fs as Arc<dyn FileSystem>, ws);
    assert!(exec.register(SkyFunctionName::ACTION_EXECUTION, Arc::new(Const)));
    let k = SkyKey::ActionExecution("a".into());
    exec.evaluator.evaluate(std::slice::from_ref(&k));
    assert!(exec.evaluator.contains(&k));
    assert_eq!(exec.discard_analysis_cache(), 1);
    assert!(!exec.evaluator.contains(&k));
}

// ---------------------------------------------------------------------------- actions

struct FakeActions {
    graph: HashMap<&'static str, (Vec<&'static str>, Vec<&'static str>)>, // id -> (source rel paths, generated ids)
    ws: PathFragment,
    fs: Arc<InMemoryFileSystem>,
    ran: Mutex<Vec<String>>,
    /// Outputs only depend on this many leading bytes of the first source (to test pruning).
    prefix_only: bool,
}

impl ActionRunner for FakeActions {
    fn inputs(&self, id: &str) -> Option<ActionInputs> {
        let (srcs, gens) = self.graph.get(id)?;
        Some(ActionInputs {
            sources: srcs.iter().map(|s| rooted(&self.ws, s)).collect(),
            generated: gens.iter().map(std::string::ToString::to_string).collect(),
        })
    }
    fn run(&self, id: &str) -> Result<String, String> {
        self.ran.lock().unwrap().push(id.to_string());
        let (srcs, _) = self.graph.get(id).ok_or("unknown")?;
        let mut h = String::new();
        for s in srcs {
            let b = self
                .fs
                .read_file(&self.ws.get_relative_str(s))
                .map_err(|e| e.to_string())?;
            let b = if self.prefix_only {
                b[..1.min(b.len())].to_vec()
            } else {
                b
            };
            h.push_str(&String::from_utf8_lossy(&b));
        }
        Ok(format!("{id}:{h}"))
    }
}

#[test]
fn action_execution_nodes_rerun_only_when_inputs_change_and_prune_equal_outputs() {
    let (fs, ws) = mem_world(&[("src/a.c", "AAA"), ("src/b.c", "BBB")]);
    let mut graph = HashMap::new();
    graph.insert("compile_a", (vec!["src/a.c"], vec![]));
    graph.insert("compile_b", (vec!["src/b.c"], vec![]));
    graph.insert("link", (vec![], vec!["compile_a", "compile_b"]));
    let runner = Arc::new(FakeActions {
        graph,
        ws: ws.clone(),
        fs: Arc::clone(&fs),
        ran: Mutex::new(vec![]),
        prefix_only: true,
    });
    let mut e = old_style_evaluator(&fs, &ws);
    e.register_function(
        SkyFunctionName::ACTION_EXECUTION,
        Arc::new(ActionExecutionFunction {
            runner: runner.clone(),
        }),
    );
    let link = SkyKey::ActionExecution("link".into());
    let r = e.evaluate(std::slice::from_ref(&link));
    assert_eq!(
        r.get::<ActionExecutionValue>(&link).unwrap().output_digest,
        "link:"
    );
    assert_eq!(runner.ran.lock().unwrap().len(), 3);

    // Change a.c but keep its first byte: compile_a re-runs, produces the same output, so link does not.
    runner.ran.lock().unwrap().clear();
    fs.write_file(&ws.get_relative_str("src/a.c"), b"Axx")
        .unwrap();
    e.invalidate(&[SkyKey::FileState(rooted(&ws, "src/a.c"))]);
    e.evaluate(std::slice::from_ref(&link));
    assert_eq!(*runner.ran.lock().unwrap(), vec!["compile_a".to_string()]);

    // No changes: nothing runs.
    runner.ran.lock().unwrap().clear();
    e.evaluate(std::slice::from_ref(&link));
    assert!(runner.ran.lock().unwrap().is_empty());
}

#[test]
fn action_execution_without_pruning_propagates() {
    let (fs, ws) = mem_world(&[("src/a.c", "AAA")]);
    let mut graph = HashMap::new();
    graph.insert("compile", (vec!["src/a.c"], vec![]));
    graph.insert("link", (vec![], vec!["compile"]));
    let runner = Arc::new(FakeActions {
        graph,
        ws: ws.clone(),
        fs: Arc::clone(&fs),
        ran: Mutex::new(vec![]),
        prefix_only: false,
    });
    let mut e = old_style_evaluator(&fs, &ws);
    e.register_function(
        SkyFunctionName::ACTION_EXECUTION,
        Arc::new(ActionExecutionFunction {
            runner: runner.clone(),
        }),
    );
    let link = SkyKey::ActionExecution("link".into());
    e.evaluate(std::slice::from_ref(&link));
    runner.ran.lock().unwrap().clear();
    fs.write_file(&ws.get_relative_str("src/a.c"), b"CHANGED")
        .unwrap();
    e.invalidate(&[SkyKey::FileState(rooted(&ws, "src/a.c"))]);
    let r = e.evaluate(std::slice::from_ref(&link));
    assert_eq!(
        r.get::<ActionExecutionValue>(&link).unwrap().output_digest,
        "link:"
    );
    assert_eq!(
        runner.ran.lock().unwrap().len(),
        2,
        "compile and link both re-ran"
    );
}

#[test]
fn loading_signature_changes_with_module_files_and_options() {
    let (fs, ws) = mem_world(&[("MODULE.bazel", "module(name = \"m\")\n")]);
    let s1 = loading_signature(fs.as_ref(), &ws, &["a".into()]);
    assert_eq!(s1, loading_signature(fs.as_ref(), &ws, &["a".into()]));
    assert_ne!(s1, loading_signature(fs.as_ref(), &ws, &["b".into()]));
    fs.write_file(
        &ws.get_relative_str("MODULE.bazel"),
        b"module(name = \"m2\")\n",
    )
    .unwrap();
    assert_ne!(s1, loading_signature(fs.as_ref(), &ws, &["a".into()]));
}

#[test]
fn package_lookup_follows_symlinks_detects_cycles_and_probes_sequentially() {
    let (fs, ws) = mem_world(&[
        ("pkg/BUILD.real", "filegroup(name = \"ok\", srcs = [])\n"),
        ("external/BUILD", "filegroup(name = \"ext\", srcs = [])\n"),
        (
            "prio/BUILD.bazel",
            "filegroup(name = \"from_bazel\", srcs = [])\n",
        ),
        (
            "prio/BUILD",
            "filegroup(name = \"from_build\", srcs = [])\n",
        ),
    ]);
    fs.create_symbolic_link(
        &ws.get_relative_str("pkg/BUILD"),
        &PathFragment::create("BUILD.real"),
    )
    .unwrap();
    fs.create_directory_and_parents(&ws.get_relative_str("cyc"))
        .unwrap();
    fs.create_symbolic_link(
        &ws.get_relative_str("cyc/BUILD"),
        &PathFragment::create("BUILD"),
    )
    .unwrap();

    let e = old_style_evaluator(&fs, &ws);

    // Symlinked BUILD file resolves and loads package.
    let pkg_k = SkyKey::Package(pkg("pkg"));
    let r = e.evaluate(std::slice::from_ref(&pkg_k));
    assert!(!r.has_error(), "{:?}", r.errors);
    assert!(r
        .get::<PackageValue>(&pkg_k)
        .unwrap()
        .targets
        .contains_key("ok"));

    // Symlink cycle fails persistently with cycle message.
    let cyc_k = SkyKey::Package(pkg("cyc"));
    let r_cyc = e.evaluate(std::slice::from_ref(&cyc_k));
    assert!(r_cyc.has_error());
    assert!(
        r_cyc.errors[&cyc_k].message.contains("Symlink cycle"),
        "{:?}",
        r_cyc.errors
    );

    // `//external` in main repo is forced non-existent without reading external/BUILD.
    let ext_k = SkyKey::Package(pkg("external"));
    let r_ext = e.evaluate(std::slice::from_ref(&ext_k));
    assert!(r_ext.has_error());

    // `prio` has BUILD.bazel: BUILD is never requested as a dep, so changing BUILD does not dirty prio lookup.
    let prio_lookup = SkyKey::PackageLookup(pkg("prio"));
    let r_prio = e.evaluate(std::slice::from_ref(&prio_lookup));
    assert!(
        r_prio
            .get::<PackageLookupValue>(&prio_lookup)
            .unwrap()
            .package_exists
    );
    let deps = e.direct_deps(&prio_lookup);
    assert!(
        !deps.contains(&SkyKey::FileState(rooted(&ws, "prio/BUILD"))),
        "BUILD should not be probed when BUILD.bazel exists"
    );
}

#[test]
fn notrack_incremental_state_clears_graph_on_sync() {
    let (fs, ws) = mem_world(&[("a/BUILD", "filegroup(name = \"a\", srcs = [])\n")]);
    let exec = SkyframeExecutor::new(fs as Arc<dyn FileSystem>, ws);
    exec.sync("v1");
    let k = SkyKey::PackageLookup(pkg("a"));
    exec.evaluator.evaluate(std::slice::from_ref(&k));
    assert!(exec.evaluator.contains(&k));

    exec.set_track_incremental_state(false);
    assert!(!exec.evaluator.contains(&k));
    exec.evaluator.evaluate(std::slice::from_ref(&k));
    assert!(exec.evaluator.contains(&k));
    exec.sync("v1");
    assert!(
        !exec.evaluator.contains(&k),
        "sync with tracking off clears evaluator"
    );
}

#[test]
fn package_lookup_tracks_ignores_and_deleted_options() {
    let (fs, ws) = mem_world(&[("a/BUILD", ""), ("a/sub/BUILD", "")]);
    let exec = SkyframeExecutor::new(fs.clone() as Arc<dyn FileSystem>, ws.clone());
    let k = SkyKey::PackageLookup(pkg("a/sub"));
    let lookup = || {
        exec.evaluator
            .evaluate(std::slice::from_ref(&k))
            .get::<PackageLookupValue>(&k)
            .unwrap()
            .clone()
    };
    assert!(lookup().package_exists);

    fs.write_file(&ws.get_relative_str(".bazelignore"), b"a\n")
        .unwrap();
    exec.sync("same");
    assert_eq!(lookup().reason, PackageLookupReason::Deleted);
    assert!(lookup().error_message.unwrap().contains(".bazelignore"));
    fs.write_file(&ws.get_relative_str(".bazelignore"), b"")
        .unwrap();
    fs.write_file(
        &ws.get_relative_str("REPO.bazel"),
        b"ignore_directories(['a/**'])\n",
    )
    .unwrap();
    exec.sync("same");
    assert!(lookup().error_message.unwrap().contains("REPO.bazel"));
    fs.write_file(&ws.get_relative_str("REPO.bazel"), b"")
        .unwrap();
    exec.sync("same");
    assert!(lookup().package_exists);

    exec.set_deleted_packages([pkg("a/sub")].into_iter().collect());
    assert!(lookup()
        .error_message
        .unwrap()
        .contains("--deleted_packages"));
    exec.set_deleted_packages(Default::default());
    assert!(lookup().package_exists);
}

#[test]
fn package_lookup_ignores_non_file_bazelignore() {
    let (fs, ws) = mem_world(&[("a/BUILD", "")]);
    let ignore = ws.get_relative_str(".bazelignore");
    fs.create_directory_and_parents(&ignore).unwrap();
    let exec = SkyframeExecutor::new(fs.clone() as Arc<dyn FileSystem>, ws);
    let key = SkyKey::PackageLookup(pkg("a"));
    let result = exec.evaluator.evaluate(std::slice::from_ref(&key));
    assert!(
        result
            .get::<PackageLookupValue>(&key)
            .unwrap()
            .package_exists
    );
    fs.delete(&ignore).unwrap();
    fs.write_file(&ignore, b"a\n").unwrap();
    exec.sync("same");
    let result = exec.evaluator.evaluate(std::slice::from_ref(&key));
    assert_eq!(
        result.get::<PackageLookupValue>(&key).unwrap().reason,
        PackageLookupReason::Deleted
    );
}

#[cfg(unix)]
#[test]
fn stat_diff_checks_racy_and_future_mtimes_for_all_file_types() {
    let dir = tmpdir("racy-file-states");
    let regular = dir.join("regular");
    let special = dir.join("fifo");
    std::fs::write(&regular, b"abc").unwrap();
    assert!(std::process::Command::new("mkfifo")
        .arg(&special)
        .status()
        .unwrap()
        .success());
    let fs = LocalFileSystem::default();
    let ws = PathFragment::create(dir.to_str().unwrap());
    for (name, kind) in [("regular", 0), ("regular", 1), ("fifo", 2)] {
        let rp = rooted(&ws, name);
        let st = fs.stat(&rp.as_path(), false).unwrap();
        let mtime = st.last_modified_time_ms;
        let make_value = |observed_ms| match kind {
            0 => FileStateValue::RegularFile {
                size: st.size,
                digest: vec![],
                mtime_ms: mtime,
                observed_ms,
            },
            1 => FileStateValue::RegularFileProxy {
                size: st.size,
                mtime_ms: mtime,
                node_id: st.node_id,
                observed_ms,
            },
            _ => FileStateValue::SpecialFile {
                mtime_ms: mtime,
                node_id: st.node_id,
                observed_ms,
            },
        };
        let key = SkyKey::FileState(rp);
        assert!(
            crate::diff::is_dirty(&key, &make_value(mtime - 1), &fs),
            "future {kind}"
        );
        assert!(
            crate::diff::is_dirty(
                &key,
                &make_value(mtime + crate::diff::RACY_WINDOW_MS - 1),
                &fs
            ),
            "racy {kind}"
        );
        assert!(
            !crate::diff::is_dirty(&key, &make_value(mtime + crate::diff::RACY_WINDOW_MS), &fs),
            "safe {kind}"
        );
        assert!(make_value(mtime).eq_value(&make_value(mtime + 1)));
    }
    std::fs::remove_file(regular).unwrap();
    std::fs::remove_file(special).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn containing_package_lookup_and_symlinked_ancestor_file_resolution() {
    let (fs, ws) = mem_world(&[
        ("top/BUILD", "filegroup(name = \"t\", srcs = [])\n"),
        ("real/sub/file.txt", "hello"),
    ]);
    fs.create_symbolic_link(&ws.get_relative_str("link"), &PathFragment::create("real"))
        .unwrap();
    fs.create_directory_and_parents(&ws.get_relative_str("real2/sub"))
        .unwrap();
    fs.write_file(&ws.get_relative_str("real2/sub/file.txt"), b"updated")
        .unwrap();

    let exec = SkyframeExecutor::new(fs.clone() as Arc<dyn FileSystem>, ws.clone());

    let contain_k = SkyKey::ContainingPackageLookup(pkg("top/nested/dir"));
    let r = exec.evaluator.evaluate(std::slice::from_ref(&contain_k));
    assert_eq!(
        r.get::<ContainingPackageLookupValue>(&contain_k),
        Some(&ContainingPackageLookupValue::ContainingPackage {
            containing_package_name: pkg("top"),
            containing_package_root: ws.clone(),
        })
    );

    let orphan_k = SkyKey::ContainingPackageLookup(pkg("orphan/nested"));
    let r_orphan = exec.evaluator.evaluate(std::slice::from_ref(&orphan_k));
    assert_eq!(
        r_orphan.get::<ContainingPackageLookupValue>(&orphan_k),
        Some(&ContainingPackageLookupValue::NoContainingPackage)
    );

    // FileFunction resolves symlinked ancestor directory and records FileState on the symlink.
    let file_k = SkyKey::File(rooted(&ws, "link/sub/file.txt"));
    let rf1 = exec.evaluator.evaluate(std::slice::from_ref(&file_k));
    let fv1 = rf1.get::<FileValue>(&file_k).unwrap();
    assert!(fv1.exists && fv1.is_file);
    assert_eq!(fv1.real_path, rooted(&ws, "real/sub/file.txt"));

    // Retargeting `link -> real2` invalidates `link/sub/file.txt` via `FileState(link)`.
    fs.delete(&ws.get_relative_str("link")).unwrap();
    fs.create_symbolic_link(&ws.get_relative_str("link"), &PathFragment::create("real2"))
        .unwrap();
    exec.sync("v1");
    let rf2 = exec.evaluator.evaluate(std::slice::from_ref(&file_k));
    let fv2 = rf2.get::<FileValue>(&file_k).unwrap();
    assert_eq!(fv2.real_path, rooted(&ws, "real2/sub/file.txt"));
}

#[test]
fn error_info_child_merging_walkable_graph_and_modified_file_set() {
    let cyc = ErrorInfo::from_cycle(vec![], vec![SkyKey::Precomputed("c1".into())]);
    let cat = ErrorInfo::from_error(
        &SkyKey::Precomputed("e1".into()),
        SkyFunctionError::catastrophic_transient("boom"),
    );
    assert!(cat.is_directly_transient());
    let parent = SkyKey::Precomputed("parent".into());
    let merged = ErrorInfo::from_child_errors(&parent, [&cyc, &cat]);
    assert!(!merged.is_directly_transient());
    assert!(merged.is_transitively_transient());
    assert!(merged.is_catastrophic());
    assert_eq!(merged.error.as_ref().unwrap().message, "boom");
    assert_eq!(merged.cycles.len(), 1);

    // ModifiedFileSet set equality and EverythingModified invalidation.
    let k1 = SkyKey::Precomputed("a".into());
    let k2 = SkyKey::Precomputed("b".into());
    assert_eq!(
        ModifiedFileSet::Keys(vec![k2.clone(), k1.clone(), k1.clone()]),
        ModifiedFileSet::Keys(vec![k1, k2])
    );
    assert!(ModifiedFileSet::EverythingModified
        .union(ModifiedFileSet::EverythingDeleted)
        .treat_everything_as_deleted());

    // WalkableGraph queries + NotComparableSkyValue never prunes.
    struct NcFn;
    impl SkyFunction for NcFn {
        fn compute(
            &self,
            _key: &SkyKey,
            _env: &mut Environment<'_>,
        ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
            Ok(Some(Arc::new(NotComparableSkyValue(42i32))))
        }
    }
    let mut eval = InMemoryMemoizingEvaluator::new();
    eval.register_function(SkyFunctionName("NC"), Arc::new(NcFn));
    let nc_key = SkyKey::Custom {
        function_name: SkyFunctionName("NC"),
        argument: "line1\nline2".into(),
    };
    assert_eq!(nc_key.canonical_name(), "NC:line1_line2");
    let r1 = eval.evaluate(std::slice::from_ref(&nc_key));
    assert!(!r1.has_error());
    assert_eq!(
        eval.get_successful_values(std::slice::from_ref(&nc_key))
            .len(),
        1
    );
    let missing_key = SkyKey::Precomputed("missing".into());
    let me = eval.get_missing_and_exceptions(&[nc_key.clone(), missing_key.clone()]);
    assert!(!me.contains_key(&nc_key));
    assert_eq!(me.get(&missing_key), Some(&None));

    eval.invalidate(std::slice::from_ref(&nc_key));
    let r2 = eval.evaluate(std::slice::from_ref(&nc_key));
    assert!(
        !r2.stats.pruned.contains(&nc_key),
        "NotComparableSkyValue must not be pruned"
    );
}

#[test]
fn package_lookup_and_load_preserve_repo_did_you_mean_suggestion() {
    use zel_cmdline::{RepositoryMapping, RepositoryName};
    use zel_packages::lookup::RepoResolverSlot;

    let (fs, ws) = mem_world(&[("BUILD", "filegroup(name = \"root\", srcs = [])\n")]);
    let mut rr = SimpleRepoResolver::new(ws.clone());
    rr.apparent.insert(String::new(), RepositoryName::main());
    rr.apparent.insert(
        "rules_rs".into(),
        RepositoryName::create("rules_rs+").unwrap(),
    );
    let slot = RepoResolverSlot::new();
    let rr_arc: Arc<dyn zel_packages::RepoResolver> = Arc::new(rr);
    slot.set(Some(Arc::clone(&rr_arc)));

    let exec = SkyframeExecutor::with_functions_and_resolver(
        fs as Arc<dyn FileSystem>,
        ws,
        Vec::new(),
        slot,
    );

    // 1. Non-visible repo from main repository with typo -> preserves `(did you mean 'rules_rs'?)`.
    let main_mapping = rr_arc.mapping(&RepositoryName::main());
    let non_vis_main = main_mapping.get("rules_r");
    assert!(!non_vis_main.is_visible());
    let pkg_non_vis_main =
        PackageIdentifier::create(non_vis_main, PathFragment::create("rust")).unwrap();
    let lookup_key_main = SkyKey::PackageLookup(pkg_non_vis_main.clone());
    let res_main = exec
        .evaluator
        .evaluate(std::slice::from_ref(&lookup_key_main));
    let err_main = res_main.errors.get(&lookup_key_main).unwrap();
    assert_eq!(
        err_main.message,
        "no such package '@@[unknown repo 'rules_r' requested from @@ (did you mean 'rules_rs'?)]//rust': \
         The repository '@@[unknown repo 'rules_r' requested from @@ (did you mean 'rules_rs'?)]' could not be resolved: \
         No repository visible as '@rules_r' from main repository (did you mean 'rules_rs'?)"
    );

    // 2. Non-visible repo from external repository `@@helper+` -> preserves owner and suggestion.
    let helper_owner = RepositoryName::create("helper+").unwrap();
    let helper_mapping = RepositoryMapping::new_ordered(
        vec![(
            "helper_dep".to_string(),
            RepositoryName::create("helper_dep+").unwrap(),
        )],
        helper_owner,
    );
    let non_vis_ext = helper_mapping.get("helper_deb");
    let pkg_non_vis_ext =
        PackageIdentifier::create(non_vis_ext, PathFragment::create("sub")).unwrap();
    let lookup_key_ext = SkyKey::PackageLookup(pkg_non_vis_ext);
    let res_ext = exec
        .evaluator
        .evaluate(std::slice::from_ref(&lookup_key_ext));
    let err_ext = res_ext.errors.get(&lookup_key_ext).unwrap();
    assert_eq!(
        err_ext.message,
        "no such package '@@[unknown repo 'helper_deb' requested from @@helper+ (did you mean 'helper_dep'?)]//sub': \
         The repository '@@[unknown repo 'helper_deb' requested from @@helper+ (did you mean 'helper_dep'?)]' could not be resolved: \
         No repository visible as '@helper_deb' from repository '@@helper+' (did you mean 'helper_dep'?)"
    );

    // 3. Visible-but-unresolved repo name against installed RepoResolverSlot -> computes suggestion.
    let pkg_vis_missing = PackageIdentifier::create(
        RepositoryName::create("rules_r").unwrap(),
        PathFragment::create("rust"),
    )
    .unwrap();
    let lookup_key_vis = SkyKey::PackageLookup(pkg_vis_missing);
    let res_vis = exec
        .evaluator
        .evaluate(std::slice::from_ref(&lookup_key_vis));
    let err_vis = res_vis.errors.get(&lookup_key_vis).unwrap();
    assert_eq!(
        err_vis.message,
        "no such package '@@[unknown repo 'rules_r' requested from @@ (did you mean 'rules_rs'?)]//rust': \
         The repository '@@[unknown repo 'rules_r' requested from @@ (did you mean 'rules_rs'?)]' could not be resolved: \
         No repository visible as '@rules_r' from main repository (did you mean 'rules_rs'?)"
    );

    // 4. `PackageLoader::load_package` backed by `exec.package_cache()` preserves identical wording.
    exec.sync("opts-v1");
    let mut cfg = LoaderConfig::new(exec.recording_fs(), rr_arc);
    cfg.package_cache = Some(exec.package_cache());
    let loader = PackageLoader::new(cfg);
    let load_err = loader.load_package(&pkg_non_vis_main).unwrap_err();
    assert_eq!(load_err.message, err_main.message);
}

#[test]
fn repository_directory_value_is_not_comparable_and_marks_dependents_dirty() {
    use crate::{
        Environment, RepositoryDirectoryValue, SkyFunction, SkyFunctionError, SkyFunctionName,
        SkyValue,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zel_cmdline::RepositoryName;

    #[derive(Debug, PartialEq, Eq)]
    struct CounterVal(usize);
    impl SkyValue for CounterVal {
        fn eq_value(&self, other: &dyn SkyValue) -> bool {
            sky_eq(self, other)
        }
    }

    struct RepoFn;
    impl SkyFunction for RepoFn {
        fn compute(
            &self,
            _key: &SkyKey,
            _env: &mut Environment<'_>,
        ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
            Ok(Some(Arc::new(RepositoryDirectoryValue::Success {
                path: PathFragment::create("/ext/foo+"),
                exclude_from_vendoring: false,
            })))
        }
    }

    struct DepFn {
        repo_key: SkyKey,
        evals: Arc<AtomicUsize>,
    }
    impl SkyFunction for DepFn {
        fn compute(
            &self,
            _key: &SkyKey,
            env: &mut Environment<'_>,
        ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
            if env.get_value(&self.repo_key).is_none() {
                return Ok(None);
            }
            let n = self.evals.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(Some(Arc::new(CounterVal(n))))
        }
    }

    let v1 = RepositoryDirectoryValue::Success {
        path: PathFragment::create("/ext/foo+"),
        exclude_from_vendoring: false,
    };
    let v2 = v1.clone();
    assert!(v1.is_repository_exists());
    // NotComparableSkyValue: identical payloads must still compare unequal for Skyframe pruning.
    assert!(!v1.eq_value(&v2));
    assert!(v1.is_not_comparable());

    let evals = Arc::new(AtomicUsize::new(0));
    let repo_key = SkyKey::RepositoryDirectory(RepositoryName::create_unvalidated("foo+"));
    let dep_key = SkyKey::Custom {
        function_name: SkyFunctionName("DEP_ON_REPO"),
        argument: "x".into(),
    };
    let mut evaluator = crate::InMemoryMemoizingEvaluator::new();
    evaluator.register_function(SkyFunctionName::REPOSITORY_DIRECTORY, Arc::new(RepoFn));
    evaluator.register_function(
        SkyFunctionName("DEP_ON_REPO"),
        Arc::new(DepFn {
            repo_key: repo_key.clone(),
            evals: evals.clone(),
        }),
    );

    evaluator.evaluate(std::slice::from_ref(&dep_key));
    assert_eq!(evals.load(Ordering::SeqCst), 1);

    // Invalidating the repository directory forces the dependent to re-evaluate even though the
    // new RepositoryDirectoryValue has the exact same path and flags.
    evaluator.invalidate(std::slice::from_ref(&repo_key));
    evaluator.evaluate(std::slice::from_ref(&dep_key));
    assert_eq!(evals.load(Ordering::SeqCst), 2);
}

// ---------------------------------------------------------------------------- watchfs

struct CountingLocalFs {
    inner: LocalFileSystem,
    stats: std::sync::atomic::AtomicUsize,
}

impl CountingLocalFs {
    fn new() -> Self {
        Self {
            inner: LocalFileSystem::default(),
            stats: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn stat_count(&self) -> usize {
        self.stats.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn reset_stats(&self) {
        self.stats.store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

impl FileSystem for CountingLocalFs {
    fn digest_hash_function(&self) -> zel_vfs::DigestHashFunction {
        self.inner.digest_hash_function()
    }
    fn is_os_filesystem(&self) -> bool {
        true
    }
    fn stat(
        &self,
        path: &PathFragment,
        follow_symlinks: bool,
    ) -> std::io::Result<zel_vfs::FileStatus> {
        self.stats.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.stat(path, follow_symlinks)
    }
    fn read_file(&self, path: &PathFragment) -> std::io::Result<Vec<u8>> {
        self.inner.read_file(path)
    }
    fn write_file(&self, path: &PathFragment, content: &[u8]) -> std::io::Result<()> {
        self.inner.write_file(path, content)
    }
    fn create_directory(&self, path: &PathFragment) -> std::io::Result<bool> {
        self.inner.create_directory(path)
    }
    fn create_directory_and_parents(&self, path: &PathFragment) -> std::io::Result<()> {
        self.inner.create_directory_and_parents(path)
    }
    fn readdir(&self, path: &PathFragment) -> std::io::Result<Vec<zel_vfs::Dirent>> {
        self.inner.readdir(path)
    }
    fn delete(&self, path: &PathFragment) -> std::io::Result<bool> {
        self.inner.delete(path)
    }
    fn rename(&self, source: &PathFragment, target: &PathFragment) -> std::io::Result<()> {
        self.inner.rename(source, target)
    }
    fn create_symbolic_link(
        &self,
        link_path: &PathFragment,
        target_fragment: &PathFragment,
    ) -> std::io::Result<()> {
        self.inner.create_symbolic_link(link_path, target_fragment)
    }
    fn read_symbolic_link(&self, link_path: &PathFragment) -> std::io::Result<PathFragment> {
        self.inner.read_symbolic_link(link_path)
    }
}

fn backdate(path: &std::path::Path) {
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

#[test]
fn watchfs_detects_file_edit_incrementally_without_full_stat_scan() {
    let dir = tmpdir("watchfs-edit");
    let ws = PathFragment::create(dir.to_str().unwrap());
    std::fs::write(dir.join("a.txt"), "initial-a").unwrap();
    std::fs::write(dir.join("b.txt"), "initial-b").unwrap();
    backdate(&dir.join("a.txt"));
    backdate(&dir.join("b.txt"));

    let counting = Arc::new(CountingLocalFs::new());
    let fs: Arc<dyn FileSystem> = counting.clone();
    let exec = SkyframeExecutor::new(Arc::clone(&fs), ws.clone());
    let watcher = Arc::new(WatchFsDiffAwareness::new());
    exec.set_diff_awareness(watcher.clone());

    let ka = SkyKey::FileState(rooted(&ws, "a.txt"));
    let kb = SkyKey::FileState(rooted(&ws, "b.txt"));
    assert!(!exec
        .evaluator
        .evaluate(&[ka.clone(), kb.clone()])
        .has_error());

    // Warm diff with no edits: zero stat calls on Linux.
    counting.reset_stats();
    let diff0 = watcher.get_diff(&exec.evaluator, fs.as_ref());
    assert_eq!(diff0, ModifiedFileSet::Nothing);
    #[cfg(target_os = "linux")]
    {
        assert!(watcher.is_native_active());
        assert_eq!(counting.stat_count(), 0, "warm no-op diff must not stat");
        assert_eq!(watcher.fallback_count(), 0);
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        assert!(watcher.is_native_active());
        assert_eq!(watcher.fallback_count(), 0);
        assert!(watcher.incremental_diff_count() >= 1);
    }

    // Edit only a.txt: only a.txt is invalidated, without statting tracked files.
    std::fs::write(dir.join("a.txt"), "updated-content-a").unwrap();
    counting.reset_stats();
    let diff1 = watcher.get_diff(&exec.evaluator, fs.as_ref());
    assert_eq!(diff1, ModifiedFileSet::Keys(vec![ka.clone()]));
    #[cfg(target_os = "linux")]
    {
        assert_eq!(
            counting.stat_count(),
            0,
            "incremental edit diff must not run a stat scan"
        );
        assert_eq!(watcher.fallback_count(), 0);
        assert!(watcher.incremental_diff_count() >= 2);
    }

    crate::diff::apply_diff(&exec.evaluator, &diff1);
    let r = exec.evaluator.evaluate(&[ka.clone(), kb.clone()]);
    assert!(matches!(
        r.get::<FileStateValue>(&ka),
        Some(FileStateValue::RegularFile { size: 17, .. })
    ));
    assert!(
        !r.stats.evaluated.contains(&kb),
        "untouched file must remain cached: {:?}",
        r.stats.evaluated
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
#[test]
fn watchfs_detects_edits_even_when_size_and_mtime_are_restored() {
    let dir = tmpdir("watchfs-restored-mtime");
    let path = dir.join("input.txt");
    std::fs::write(&path, "original").unwrap();
    backdate(&path);
    let old_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    let root = PathFragment::create(dir.to_str().unwrap());
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
    let exec = SkyframeExecutor::new(Arc::clone(&fs), root.clone());
    let watcher = Arc::new(WatchFsDiffAwareness::new());
    exec.set_diff_awareness(watcher.clone());
    let key = SkyKey::FileState(rooted(&root, "input.txt"));
    assert!(!exec
        .evaluator
        .evaluate(std::slice::from_ref(&key))
        .has_error());
    std::fs::write(&path, "modified").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old_mtime)
        .unwrap();
    let diff = watcher.get_diff(&exec.evaluator, fs.as_ref());
    assert_eq!(diff, ModifiedFileSet::Keys(vec![key]));
    assert_eq!(watcher.fallback_count(), 0);
    drop(exec);
    drop(watcher);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
#[test]
fn watchfs_detects_external_source_edits_inside_excluded_output_base() {
    let dir = tmpdir("watchfs-external-source");
    let workspace = dir.join("workspace");
    let output = dir.join("output");
    let external = output.join("external");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(external.join("repo")).unwrap();
    std::fs::write(external.join("repo/input"), "original").unwrap();
    std::fs::write(output.join("cache"), "original").unwrap();
    let ws = PathFragment::create(workspace.to_str().unwrap());
    let output = PathFragment::create(output.to_str().unwrap());
    let external = PathFragment::create(external.to_str().unwrap());
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
    let exec = SkyframeExecutor::new(Arc::clone(&fs), ws.clone());
    let watcher = Arc::new(WatchFsDiffAwareness::with_root_boundaries_and_exclusions(
        &[ws, external.clone()],
        std::slice::from_ref(&output),
    ));
    exec.set_diff_awareness(watcher.clone());
    let source = SkyKey::FileState(rooted(&external, "repo/input"));
    let cache = SkyKey::FileState(rooted(&output, "cache"));
    assert!(!exec
        .evaluator
        .evaluate(&[source.clone(), cache.clone()])
        .has_error());
    // FSEvents can still report the fixture writes made just before the stream started. Let
    // those settle (re-evaluating after each report) before asserting that nothing changed.
    let mut settled = false;
    for _ in 0..40 {
        if watcher.get_diff(&exec.evaluator, fs.as_ref()) == ModifiedFileSet::Nothing {
            settled = true;
            break;
        }
        assert!(!exec
            .evaluator
            .evaluate(&[source.clone(), cache.clone()])
            .has_error());
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        settled,
        "watcher kept reporting changes for untouched files"
    );
    std::fs::write(output.get_relative_str("cache").path_string(), "changed").unwrap();
    std::fs::write(
        external.get_relative_str("repo/input").path_string(),
        "updated",
    )
    .unwrap();
    assert_eq!(
        watcher.get_diff(&exec.evaluator, fs.as_ref()),
        ModifiedFileSet::Keys(vec![source])
    );
    assert_eq!(watcher.fallback_count(), 0);
    drop(exec);
    drop(watcher);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn watchfs_file_creation_and_deletion_invalidate_parent_directory_listing() {
    let dir = tmpdir("watchfs-create-delete");
    let ws = PathFragment::create(dir.to_str().unwrap());
    std::fs::create_dir_all(dir.join("pkg")).unwrap();
    std::fs::write(dir.join("pkg").join("gone.txt"), "bye").unwrap();
    backdate(&dir.join("pkg").join("gone.txt"));

    let counting = Arc::new(CountingLocalFs::new());
    let fs: Arc<dyn FileSystem> = counting.clone();
    let exec = SkyframeExecutor::new(Arc::clone(&fs), ws.clone());
    let watcher = Arc::new(WatchFsDiffAwareness::new());
    exec.set_diff_awareness(watcher.clone());

    let k_dir = SkyKey::DirectoryListingState(rooted(&ws, "pkg"));
    let k_gone = SkyKey::FileState(rooted(&ws, "pkg/gone.txt"));
    let k_new = SkyKey::FileState(rooted(&ws, "pkg/added.txt"));
    let roots = [k_dir.clone(), k_gone.clone(), k_new.clone()];
    assert!(!exec.evaluator.evaluate(&roots).has_error());

    // 1. Create a new file -> invalidates both FileState(added.txt) and DirectoryListingState(pkg).
    std::fs::write(dir.join("pkg").join("added.txt"), "hello").unwrap();
    counting.reset_stats();
    let diff_create = watcher.get_diff(&exec.evaluator, fs.as_ref());
    let ModifiedFileSet::Keys(keys) = &diff_create else {
        panic!("expected keys diff on file creation, got {diff_create:?}");
    };
    assert!(keys.contains(&k_new), "missing new file key: {keys:?}");
    assert!(
        keys.contains(&k_dir),
        "missing parent directory listing key: {keys:?}"
    );
    assert!(!keys.contains(&k_gone), "unrelated file dirtied: {keys:?}");
    #[cfg(target_os = "linux")]
    assert_eq!(counting.stat_count(), 0);

    crate::diff::apply_diff(&exec.evaluator, &diff_create);
    let r = exec.evaluator.evaluate(&roots);
    assert!(matches!(
        r.get::<FileStateValue>(&k_new),
        Some(FileStateValue::RegularFile { size: 5, .. })
    ));
    assert_eq!(
        r.get::<DirectoryListingStateValue>(&k_dir)
            .unwrap()
            .entries
            .len(),
        2
    );

    // 2. Delete gone.txt -> invalidates both FileState(gone.txt) and DirectoryListingState(pkg).
    std::fs::remove_file(dir.join("pkg").join("gone.txt")).unwrap();
    counting.reset_stats();
    let diff_del = watcher.get_diff(&exec.evaluator, fs.as_ref());
    let ModifiedFileSet::Keys(keys) = &diff_del else {
        panic!("expected keys diff on file deletion, got {diff_del:?}");
    };
    assert!(keys.contains(&k_gone), "missing deleted file key: {keys:?}");
    assert!(
        keys.contains(&k_dir),
        "missing parent directory listing key: {keys:?}"
    );
    #[cfg(target_os = "linux")]
    assert_eq!(counting.stat_count(), 0);

    crate::diff::apply_diff(&exec.evaluator, &diff_del);
    let r2 = exec.evaluator.evaluate(&roots);
    assert_eq!(
        r2.get::<FileStateValue>(&k_gone),
        Some(&FileStateValue::NonExistent)
    );
    assert_eq!(
        r2.get::<DirectoryListingStateValue>(&k_dir)
            .unwrap()
            .entries
            .len(),
        1
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn watchfs_newly_created_subdirectory_and_file_inside_it_are_detected() {
    let dir = tmpdir("watchfs-new-subdir");
    let ws = PathFragment::create(dir.to_str().unwrap());

    let counting = Arc::new(CountingLocalFs::new());
    let fs: Arc<dyn FileSystem> = counting.clone();
    let exec = SkyframeExecutor::new(Arc::clone(&fs), ws.clone());
    let watcher = Arc::new(WatchFsDiffAwareness::new());
    exec.set_diff_awareness(watcher.clone());

    let k_root_dir = SkyKey::DirectoryListingState(rooted(&ws, ""));
    let k_sub_file = SkyKey::FileState(rooted(&ws, "sub/nested.txt"));
    let roots = [k_root_dir.clone(), k_sub_file.clone()];
    let r0 = exec.evaluator.evaluate(&roots);
    assert!(!r0.has_error());
    assert_eq!(
        r0.get::<FileStateValue>(&k_sub_file),
        Some(&FileStateValue::NonExistent)
    );

    // Create a brand new subdirectory and immediately write a file inside it.
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub").join("nested.txt"), "v1").unwrap();

    counting.reset_stats();
    let diff1 = watcher.get_diff(&exec.evaluator, fs.as_ref());
    let ModifiedFileSet::Keys(keys) = &diff1 else {
        panic!("expected keys diff after creating sub/nested.txt, got {diff1:?}");
    };
    assert!(keys.contains(&k_root_dir), "{keys:?}");
    assert!(keys.contains(&k_sub_file), "{keys:?}");
    #[cfg(target_os = "linux")]
    assert_eq!(counting.stat_count(), 0);

    crate::diff::apply_diff(&exec.evaluator, &diff1);
    let k_sub_dir = SkyKey::DirectoryListingState(rooted(&ws, "sub"));
    let r1 = exec
        .evaluator
        .evaluate(&[k_root_dir, k_sub_dir, k_sub_file.clone()]);
    assert!(matches!(
        r1.get::<FileStateValue>(&k_sub_file),
        Some(FileStateValue::RegularFile { size: 2, .. })
    ));

    // Subsequent edit inside the newly created subdirectory is detected incrementally.
    std::fs::write(dir.join("sub").join("nested.txt"), "v2-longer").unwrap();
    counting.reset_stats();
    let diff2 = watcher.get_diff(&exec.evaluator, fs.as_ref());
    assert_eq!(diff2, ModifiedFileSet::Keys(vec![k_sub_file.clone()]));
    #[cfg(target_os = "linux")]
    {
        assert_eq!(counting.stat_count(), 0);
        assert_eq!(watcher.fallback_count(), 0);
    }

    crate::diff::apply_diff(&exec.evaluator, &diff2);
    let r2 = exec.evaluator.evaluate(std::slice::from_ref(&k_sub_file));
    assert!(matches!(
        r2.get::<FileStateValue>(&k_sub_file),
        Some(FileStateValue::RegularFile { size: 9, .. })
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn watchfs_top_level_create_only_reconciles_changed_child_subtrees() {
    let dir = tmpdir("watchfs-child-reconcile");
    std::fs::create_dir_all(dir.join("unchanged/deep")).unwrap();
    let ws = PathFragment::create(dir.to_str().unwrap());
    let counting = Arc::new(CountingLocalFs::new());
    let fs: Arc<dyn FileSystem> = counting.clone();
    let exec = SkyframeExecutor::new(Arc::clone(&fs), ws.clone());
    let watcher = Arc::new(WatchFsDiffAwareness::with_root_boundaries(
        std::slice::from_ref(&ws),
    ));
    exec.set_diff_awareness(watcher.clone());
    let root_listing = SkyKey::DirectoryListingState(rooted(&ws, ""));
    let missing = SkyKey::FileState(rooted(&ws, "new/nested/deeper/input"));
    let mut keys = vec![root_listing.clone(), missing.clone()];
    for i in 0..32 {
        let name = format!("unchanged/deep/file-{i}");
        std::fs::write(dir.join(&name), "unchanged").unwrap();
        backdate(&dir.join(&name));
        keys.push(SkyKey::FileState(rooted(&ws, &name)));
    }
    assert!(!exec.evaluator.evaluate(&keys).has_error());
    // FSEvents can still report the fixture writes and `backdate` calls made just before the
    // stream started, and it may do so after the first reconcile. Drain until the watcher has
    // been quiet for several consecutive polls so those stale reports cannot reach the measured
    // diff below.
    let mut quiet = 0;
    for _ in 0..100 {
        match watcher.get_diff(&exec.evaluator, fs.as_ref()) {
            ModifiedFileSet::Nothing => quiet += 1,
            diff => {
                quiet = 0;
                crate::diff::apply_diff(&exec.evaluator, &diff);
                assert!(!exec.evaluator.evaluate(&keys).has_error());
            }
        }
        if quiet >= 5 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        quiet >= 5,
        "watcher kept reporting changes for untouched files"
    );

    std::fs::write(dir.join("unrelated"), "new").unwrap();
    counting.reset_stats();
    assert_eq!(
        watcher.get_diff(&exec.evaluator, fs.as_ref()),
        ModifiedFileSet::Keys(vec![root_listing.clone()])
    );
    assert_eq!(
        counting.stat_count(),
        0,
        "unchanged deep paths must not be statted"
    );

    std::fs::create_dir_all(dir.join("new/nested/deeper")).unwrap();
    std::fs::write(dir.join("new/nested/deeper/input"), "created").unwrap();
    counting.reset_stats();
    let diff = watcher.get_diff(&exec.evaluator, fs.as_ref());
    assert_eq!(
        diff,
        ModifiedFileSet::Keys(vec![root_listing, missing.clone()])
    );
    assert!(
        counting.stat_count() <= 1,
        "only the missing descendant needs a stat"
    );
    crate::diff::apply_diff(&exec.evaluator, &diff);
    assert!(matches!(
        exec.evaluator
            .evaluate(std::slice::from_ref(&missing))
            .get::<FileStateValue>(&missing),
        Some(FileStateValue::RegularFile { size: 7, .. })
    ));
    drop(exec);
    drop(watcher);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn watchfs_file_rename_invalidates_both_old_and_new_paths() {
    let dir = tmpdir("watchfs-rename");
    let ws = PathFragment::create(dir.to_str().unwrap());
    std::fs::write(dir.join("old.txt"), "moved-payload").unwrap();
    std::fs::write(dir.join("keep.txt"), "steady").unwrap();
    backdate(&dir.join("old.txt"));
    backdate(&dir.join("keep.txt"));

    let counting = Arc::new(CountingLocalFs::new());
    let fs: Arc<dyn FileSystem> = counting.clone();
    let exec = SkyframeExecutor::new(Arc::clone(&fs), ws.clone());
    let watcher = Arc::new(WatchFsDiffAwareness::new());
    exec.set_diff_awareness(watcher.clone());

    let k_old = SkyKey::FileState(rooted(&ws, "old.txt"));
    let k_new = SkyKey::FileState(rooted(&ws, "new.txt"));
    let k_keep = SkyKey::FileState(rooted(&ws, "keep.txt"));
    let k_dir = SkyKey::DirectoryListingState(rooted(&ws, ""));
    let roots = [k_old.clone(), k_new.clone(), k_keep.clone(), k_dir.clone()];
    assert!(!exec.evaluator.evaluate(&roots).has_error());

    std::fs::rename(dir.join("old.txt"), dir.join("new.txt")).unwrap();
    counting.reset_stats();
    let diff = watcher.get_diff(&exec.evaluator, fs.as_ref());
    let ModifiedFileSet::Keys(keys) = &diff else {
        panic!("expected keys diff on rename, got {diff:?}");
    };
    assert!(
        keys.contains(&k_old),
        "old path must be invalidated: {keys:?}"
    );
    assert!(
        keys.contains(&k_new),
        "new path must be invalidated: {keys:?}"
    );
    assert!(
        keys.contains(&k_dir),
        "parent listing must be invalidated: {keys:?}"
    );
    assert!(
        !keys.contains(&k_keep),
        "unrelated file must stay clean: {keys:?}"
    );
    #[cfg(target_os = "linux")]
    {
        assert_eq!(counting.stat_count(), 0);
        assert_eq!(watcher.fallback_count(), 0);
    }

    crate::diff::apply_diff(&exec.evaluator, &diff);
    let r = exec.evaluator.evaluate(&roots);
    assert_eq!(
        r.get::<FileStateValue>(&k_old),
        Some(&FileStateValue::NonExistent)
    );
    assert!(matches!(
        r.get::<FileStateValue>(&k_new),
        Some(FileStateValue::RegularFile { size: 13, .. })
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn watchfs_overflow_and_fallback_trigger_safe_full_stat_reconciliation() {
    let dir = tmpdir("watchfs-overflow");
    let ws = PathFragment::create(dir.to_str().unwrap());
    std::fs::write(dir.join("a.txt"), "v1").unwrap();
    backdate(&dir.join("a.txt"));

    let counting = Arc::new(CountingLocalFs::new());
    let fs: Arc<dyn FileSystem> = counting.clone();
    let exec = SkyframeExecutor::new(Arc::clone(&fs), ws.clone());
    let watcher = Arc::new(WatchFsDiffAwareness::new());
    exec.set_diff_awareness(watcher.clone());

    let ka = SkyKey::FileState(rooted(&ws, "a.txt"));
    assert!(!exec
        .evaluator
        .evaluate(std::slice::from_ref(&ka))
        .has_error());

    // Edit file and simulate an inotify overflow / watch-limit fallback condition.
    std::fs::write(dir.join("a.txt"), "v2-after-overflow").unwrap();
    watcher.mark_needs_full_fallback();

    let fallbacks_before = watcher.fallback_count();
    let diff = watcher.get_diff(&exec.evaluator, fs.as_ref());
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    assert_eq!(diff, ModifiedFileSet::EverythingModified);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    assert_eq!(diff, ModifiedFileSet::Keys(vec![ka.clone()]));
    assert_eq!(
        watcher.fallback_count(),
        fallbacks_before + 1,
        "overflow must trigger full stat fallback"
    );

    crate::diff::apply_diff(&exec.evaluator, &diff);
    assert!(!exec
        .evaluator
        .evaluate(std::slice::from_ref(&ka))
        .has_error());

    // Subsequent edits recover back to incremental inotify mode on Linux.
    std::fs::write(dir.join("a.txt"), "v3-incremental-again").unwrap();
    counting.reset_stats();
    let diff2 = watcher.get_diff(&exec.evaluator, fs.as_ref());
    assert_eq!(diff2, ModifiedFileSet::Keys(vec![ka]));
    #[cfg(target_os = "linux")]
    {
        assert_eq!(counting.stat_count(), 0);
        assert_eq!(watcher.fallback_count(), fallbacks_before + 1);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn watchfs_parses_inotify_buffer_and_flags_hazard_events_for_fallback() {
    use crate::watcher::{
        parse_inotify_buffer, RawInotifyEvent, IN_IGNORED, IN_ISDIR, IN_MOVED_FROM, IN_MOVED_TO,
        IN_MOVE_SELF, IN_Q_OVERFLOW, IN_UNMOUNT,
    };

    // Build a binary buffer with two events: an IN_Q_OVERFLOW and a named event.
    let mut buf = Vec::new();
    // Event 1: wd = -1, mask = IN_Q_OVERFLOW, cookie = 0, len = 0
    buf.extend_from_slice(&(-1i32).to_ne_bytes());
    buf.extend_from_slice(&IN_Q_OVERFLOW.to_ne_bytes());
    buf.extend_from_slice(&0u32.to_ne_bytes());
    buf.extend_from_slice(&0u32.to_ne_bytes());
    // Event 2: wd = 7, mask = IN_MOVED_TO, cookie = 42, len = 8, name = "foo\0\0\0\0\0"
    buf.extend_from_slice(&7i32.to_ne_bytes());
    buf.extend_from_slice(&IN_MOVED_TO.to_ne_bytes());
    buf.extend_from_slice(&42u32.to_ne_bytes());
    buf.extend_from_slice(&8u32.to_ne_bytes());
    buf.extend_from_slice(b"foo\0\0\0\0\0");

    let parsed = parse_inotify_buffer(&buf).unwrap();
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].wd, -1);
    assert_eq!(parsed[0].mask, IN_Q_OVERFLOW);
    assert!(parsed[0].name.is_empty());
    assert_eq!(parsed[1].wd, 7);
    assert_eq!(parsed[1].cookie, 42);
    assert_eq!(parsed[1].name, b"foo");

    // Verify each hazard mask flags `requires_full_fallback`.
    for mask in [
        IN_Q_OVERFLOW,
        IN_UNMOUNT,
        IN_IGNORED,
        IN_MOVE_SELF,
        IN_MOVED_FROM | IN_ISDIR,
        IN_MOVED_TO | IN_ISDIR,
    ] {
        let watcher = WatchFsDiffAwareness::new();
        let mut view = WatchView::default();
        watcher.state.lock().unwrap().process_raw_events(
            &[RawInotifyEvent {
                wd: if mask == IN_Q_OVERFLOW { -1 } else { 99 },
                mask,
                cookie: 0,
                name: b"dir".to_vec(),
            }],
            &mut view,
        );
        assert!(
            view.requires_full_fallback,
            "mask {mask:#x} must trigger full fallback"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn watchfs_drop_closes_inotify_file_descriptor_without_leaking() {
    use std::os::unix::fs::MetadataExt;

    let dir = tmpdir("watchfs-drop-fd");
    let ws = PathFragment::create(dir.to_str().unwrap());
    let ws_ino_marker = format!("ino:{:x} ", std::fs::metadata(&dir).unwrap().ino());

    let fd = {
        let watcher = WatchFsDiffAwareness::with_roots(std::slice::from_ref(&ws));
        assert!(watcher.is_native_active());
        assert!(watcher.watched_directory_count() >= 1);
        let fd = watcher.raw_fd();
        assert!(fd >= 0);
        let target = std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap();
        assert!(
            target.to_string_lossy().contains("inotify"),
            "fd {fd} should point to an inotify inode while watcher is alive, got {target:?}"
        );
        let fdinfo = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).unwrap();
        assert!(
            fdinfo.contains(&ws_ino_marker),
            "fdinfo for fd {fd} should list watch for {ws_ino_marker:?}, got:\n{fdinfo}"
        );
        fd
    };
    // Another concurrent test thread may immediately recycle the numeric fd (even for another
    // inotify instance), so verify `/proc/self/fdinfo/{fd}` no longer references our private dir's
    // watch inode if the fd exists at all.
    if let Ok(fdinfo) = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")) {
        assert!(
            !fdinfo.contains(&ws_ino_marker),
            "inotify fd {fd} must be closed on Drop, but fdinfo still references {ws_ino_marker:?}:\n{fdinfo}"
        );
    }

    // Repeated create/drop cycles must not leak inotify descriptors.
    let count_inotify_fds = || {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|e| {
                std::fs::read_link(e.path())
                    .map(|t| t.to_string_lossy().contains("inotify"))
                    .unwrap_or(false)
            })
            .count()
    };
    let before = count_inotify_fds();
    for _ in 0..64 {
        let w = WatchFsDiffAwareness::with_roots(std::slice::from_ref(&ws));
        assert!(w.is_native_active());
        drop(w);
    }
    let after = count_inotify_fds();
    assert!(
        after <= before + 16,
        "inotify fd count grew unexpectedly: before={before} after={after}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn watchfs_in_memory_fs_delegates_safely_to_stat_fallback() {
    let (fs, ws) = mem_world(&[("a/BUILD", "filegroup(name = \"a\", srcs = [])\n")]);
    let exec = SkyframeExecutor::new(fs.clone() as Arc<dyn FileSystem>, ws.clone());
    let watcher = Arc::new(WatchFsDiffAwareness::new());
    exec.set_diff_awareness(watcher.clone());

    let k = SkyKey::FileState(rooted(&ws, "a/BUILD"));
    assert!(!exec
        .evaluator
        .evaluate(std::slice::from_ref(&k))
        .has_error());

    fs.write_file(
        &ws.get_relative_str("a/BUILD"),
        b"filegroup(name = \"a2\", srcs = [])\n",
    )
    .unwrap();
    let diff = watcher.get_diff(&exec.evaluator, fs.as_ref());
    assert_eq!(diff, ModifiedFileSet::Keys(vec![k]));
    assert!(watcher.fallback_count() >= 1);
}

#[test]
fn watchfs_get_current_view_and_directory_rename_fallback() {
    let dir = tmpdir("watchfs-view-dir-rename");
    let ws = PathFragment::create(dir.to_str().unwrap());
    std::fs::create_dir_all(dir.join("sub1")).unwrap();
    std::fs::write(dir.join("sub1").join("item.txt"), "one").unwrap();
    backdate(&dir.join("sub1").join("item.txt"));

    let counting = Arc::new(CountingLocalFs::new());
    let fs: Arc<dyn FileSystem> = counting.clone();
    let exec = SkyframeExecutor::new(Arc::clone(&fs), ws.clone());
    let watcher = Arc::new(WatchFsDiffAwareness::new());
    exec.set_diff_awareness(watcher.clone());

    let k_root = SkyKey::DirectoryListingState(rooted(&ws, ""));
    let k_old_item = SkyKey::FileState(rooted(&ws, "sub1/item.txt"));
    let k_new_item = SkyKey::FileState(rooted(&ws, "sub2/item.txt"));
    let roots = [k_root.clone(), k_old_item.clone(), k_new_item.clone()];
    assert!(!exec.evaluator.evaluate(&roots).has_error());

    // Direct `get_current_view` is empty when idle and drains non-blockingly on edits.
    #[cfg(target_os = "linux")]
    {
        let idle = watcher.get_current_view();
        assert!(idle.is_empty(), "idle view should be empty: {idle:?}");
        std::fs::write(dir.join("sub1").join("item.txt"), "one-edited").unwrap();
        let active = watcher.get_current_view();
        assert!(
            active
                .modified_paths
                .contains(&ws.get_relative_str("sub1/item.txt")),
            "view should report edited file: {active:?}"
        );
        assert!(
            watcher.get_current_view().is_empty(),
            "second drain should be empty"
        );
        // Re-sync node value before testing directory rename.
        exec.evaluator.invalidate(std::slice::from_ref(&k_old_item));
        assert!(!exec.evaluator.evaluate(&roots).has_error());
    }

    // Renaming a watched directory (`mv sub1 sub2`) safely triggers fallback reconciliation
    // and attaches watches to `sub2`.
    std::fs::rename(dir.join("sub1"), dir.join("sub2")).unwrap();
    let fb_before = watcher.fallback_count();
    let diff = watcher.get_diff(&exec.evaluator, fs.as_ref());
    let ModifiedFileSet::Keys(keys) = &diff else {
        panic!("expected keys diff on directory rename, got {diff:?}");
    };
    assert!(keys.contains(&k_root), "{keys:?}");
    assert!(keys.contains(&k_old_item), "{keys:?}");
    assert!(keys.contains(&k_new_item), "{keys:?}");
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    assert!(
        watcher.fallback_count() > fb_before,
        "directory move must reconcile via fallback"
    );
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let _ = fb_before;

    crate::diff::apply_diff(&exec.evaluator, &diff);
    let r = exec.evaluator.evaluate(&roots);
    assert_eq!(
        r.get::<FileStateValue>(&k_old_item),
        Some(&FileStateValue::NonExistent)
    );
    assert!(matches!(
        r.get::<FileStateValue>(&k_new_item),
        Some(FileStateValue::RegularFile { .. })
    ));

    // Subsequent edit inside `sub2` works incrementally without stat scan.
    std::fs::write(dir.join("sub2").join("item.txt"), "after-dir-move").unwrap();
    counting.reset_stats();
    let diff2 = watcher.get_diff(&exec.evaluator, fs.as_ref());
    assert_eq!(diff2, ModifiedFileSet::Keys(vec![k_new_item]));
    #[cfg(target_os = "linux")]
    assert_eq!(counting.stat_count(), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn watchfs_reconciles_preexisting_nodes_when_attached_late_and_upgrades_missing_dir_watches() {
    let dir = tmpdir("watchfs_late_attach");
    std::fs::write(dir.join("a.txt"), "v1").unwrap();
    std::fs::write(dir.join("b.txt"), "b1").unwrap();
    // Fixtures must not be racily clean: `is_dirty` treats a file observed within
    // `RACY_WINDOW_MS` of its mtime as dirty, so a late FSEvents report for the pre-attach
    // writes would otherwise leak `a.txt`/`b.txt` into the final diff.
    backdate(&dir.join("a.txt"));
    backdate(&dir.join("b.txt"));

    let ws = PathFragment::create(&dir.to_string_lossy());
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
    let exec = SkyframeExecutor::new(Arc::clone(&fs), ws.clone());

    let k_a = SkyKey::FileState(rooted(&ws, "a.txt"));
    let k_b = SkyKey::FileState(rooted(&ws, "b.txt"));
    let k_missing = SkyKey::FileState(rooted(&ws, "late_dir/item.txt"));

    // Populate `a.txt` under StatDiffAwareness before WatchFsDiffAwareness is attached.
    let r1 = exec.evaluator.evaluate(std::slice::from_ref(&k_a));
    assert!(!r1.has_error());

    // Edit `a.txt` BEFORE attaching WatchFsDiffAwareness.
    std::fs::write(dir.join("a.txt"), "v2-edited-before-watch").unwrap();
    // The size change still reveals the edit; the old mtime keeps it from looking racy later.
    backdate(&dir.join("a.txt"));

    // Attach WatchFsDiffAwareness to the non-empty graph, then evaluate `b.txt` (which calls
    // `prepare_watch` on `ws` BEFORE `sync()` runs!).
    let watcher = Arc::new(WatchFsDiffAwareness::new());
    exec.set_diff_awareness(Arc::clone(&watcher) as Arc<dyn DiffAwareness>);
    assert!(!exec
        .evaluator
        .evaluate(&[k_b.clone(), k_missing.clone()])
        .has_error());

    // `sync()` must still detect the pre-attachment edit to `a.txt` even though `ws` is now
    // watched via `b.txt`'s `prepare_watch`.
    let report = exec.sync("opts");
    assert!(
        report.modified_keys >= 1,
        "pre-existing edited node must be invalidated on first diff after attach: {report:?}"
    );
    let r2 = exec.evaluator.evaluate(std::slice::from_ref(&k_a));
    assert!(matches!(
        r2.get::<FileStateValue>(&k_a),
        Some(FileStateValue::RegularFile { size, .. }) if *size == "v2-edited-before-watch".len() as u64
    ));

    // Now create `late_dir/item.txt`, sync, re-evaluate (upgrading the previously missing-dir
    // watch via `prepare_watch`), and verify subsequent edits inside `late_dir` are caught
    // incrementally without needing fallback.
    std::fs::create_dir_all(dir.join("late_dir")).unwrap();
    std::fs::write(dir.join("late_dir").join("item.txt"), "created").unwrap();
    let _ = exec.sync("opts");
    let r3 = exec.evaluator.evaluate(std::slice::from_ref(&k_missing));
    assert!(matches!(
        r3.get::<FileStateValue>(&k_missing),
        Some(FileStateValue::RegularFile { size, .. }) if *size == 7
    ));

    // FSEvents can still deliver the earlier `a.txt` edit and the `late_dir` creation. Let those
    // settle (applying and re-evaluating after each report) before the edit under test.
    let all = [k_a, k_b, k_missing.clone()];
    let mut settled = false;
    for _ in 0..40 {
        let diff = watcher.get_diff(&exec.evaluator, fs.as_ref());
        if diff == ModifiedFileSet::Nothing {
            settled = true;
            break;
        }
        crate::diff::apply_diff(&exec.evaluator, &diff);
        assert!(!exec.evaluator.evaluate(&all).has_error());
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        settled,
        "watcher kept reporting changes for untouched files"
    );

    std::fs::write(
        dir.join("late_dir").join("item.txt"),
        "edited-after-upgrade",
    )
    .unwrap();
    let diff = watcher.get_diff(&exec.evaluator, fs.as_ref());
    assert_eq!(diff, ModifiedFileSet::Keys(vec![k_missing]));

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn watchfs_invalidates_descendants_when_directory_symlink_is_repointed() {
    let dir = tmpdir("watchfs_symlink_repoint");
    let target_a = dir.join("target_a");
    let target_b = dir.join("target_b");
    std::fs::create_dir_all(&target_a).unwrap();
    std::fs::create_dir_all(&target_b).unwrap();
    std::fs::write(target_a.join("foo.txt"), "from_a").unwrap();
    std::fs::write(target_b.join("foo.txt"), "from_b_longer").unwrap();
    std::fs::write(target_b.join("extra.txt"), "extra").unwrap();
    std::os::unix::fs::symlink(&target_a, dir.join("link_dir")).unwrap();

    let ws = PathFragment::create(&dir.to_string_lossy());
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
    let exec = SkyframeExecutor::new(Arc::clone(&fs), ws.clone());
    let watcher = Arc::new(WatchFsDiffAwareness::new());
    exec.set_diff_awareness(Arc::clone(&watcher) as Arc<dyn DiffAwareness>);

    let k_link_file = SkyKey::FileState(rooted(&ws, "link_dir/foo.txt"));
    let k_link_dir = SkyKey::DirectoryListingState(rooted(&ws, "link_dir"));
    let roots = [k_link_file.clone(), k_link_dir.clone()];
    let r1 = exec.evaluator.evaluate(&roots);
    assert!(matches!(
        r1.get::<FileStateValue>(&k_link_file),
        Some(FileStateValue::RegularFile { size, .. }) if *size == 6
    ));
    assert_eq!(
        r1.get::<DirectoryListingStateValue>(&k_link_dir)
            .unwrap()
            .entries
            .len(),
        1
    );

    // Atomically repoint `link_dir` from `target_a` to `target_b` (emits IN_MOVED_TO without
    // IN_ISDIR because the moved entry is a symlink, not a directory).
    let tmp_link = dir.join(".link_dir.new");
    std::os::unix::fs::symlink(&target_b, &tmp_link).unwrap();
    std::fs::rename(&tmp_link, dir.join("link_dir")).unwrap();

    let diff = watcher.get_diff(&exec.evaluator, fs.as_ref());
    let ModifiedFileSet::Keys(keys) = &diff else {
        panic!("expected keys diff on symlink repoint, got {diff:?}");
    };
    assert!(
        keys.contains(&k_link_file),
        "descendant FILE_STATE under repointed symlink must be invalidated: {keys:?}"
    );
    assert!(
        keys.contains(&k_link_dir),
        "DIRECTORY_LISTING_STATE of repointed symlink must be invalidated: {keys:?}"
    );

    crate::diff::apply_diff(&exec.evaluator, &diff);
    let r2 = exec.evaluator.evaluate(&roots);
    assert!(matches!(
        r2.get::<FileStateValue>(&k_link_file),
        Some(FileStateValue::RegularFile { size, .. }) if *size == "from_b_longer".len() as u64
    ));
    assert_eq!(
        r2.get::<DirectoryListingStateValue>(&k_link_dir)
            .unwrap()
            .entries
            .len(),
        2
    );

    // Subsequent edits inside `target_b` must be detected via the refreshed watch on `link_dir`.
    std::fs::write(target_b.join("foo.txt"), "from_b_updated").unwrap();
    let diff2 = watcher.get_diff(&exec.evaluator, fs.as_ref());
    assert_eq!(diff2, ModifiedFileSet::Keys(vec![k_link_file]));

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn watchfs_overflow_resets_stale_watch_mappings_and_rewatches_recreated_dir() {
    use crate::watcher::{RawInotifyEvent, IN_Q_OVERFLOW};

    let dir = tmpdir("watchfs_overflow_reset");
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("a.txt"), "v1").unwrap();

    let ws = PathFragment::create(&dir.to_string_lossy());
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
    let exec = SkyframeExecutor::new(Arc::clone(&fs), ws.clone());
    let watcher = Arc::new(WatchFsDiffAwareness::new());
    exec.set_diff_awareness(Arc::clone(&watcher) as Arc<dyn DiffAwareness>);

    let k_a = SkyKey::FileState(rooted(&ws, "sub/a.txt"));
    assert!(!exec
        .evaluator
        .evaluate(std::slice::from_ref(&k_a))
        .has_error());
    assert!(watcher.watched_directory_count() >= 1);

    // Replace `sub` with a brand-new directory (new inode) and simulate an `IN_Q_OVERFLOW` that
    // dropped the kernel's `IN_DELETE_SELF` / `IN_IGNORED` notifications.
    std::fs::remove_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("a.txt"), "v2-recreated").unwrap();
    {
        let mut state = watcher.state.lock().unwrap();
        let mut view = WatchView::default();
        state.process_raw_events(
            &[RawInotifyEvent {
                wd: -1,
                mask: IN_Q_OVERFLOW,
                cookie: 0,
                name: Vec::new(),
            }],
            &mut view,
        );
        assert!(view.requires_full_fallback);
    }
    assert_eq!(
        watcher.watched_directory_count(),
        0,
        "IN_Q_OVERFLOW must clear stale watch mappings"
    );

    // First `get_diff` re-attaches fresh watches to the recreated `sub` inode and catches `v2`.
    let diff1 = watcher.get_diff(&exec.evaluator, fs.as_ref());
    assert_eq!(diff1, ModifiedFileSet::Keys(vec![k_a.clone()]));
    crate::diff::apply_diff(&exec.evaluator, &diff1);
    assert!(!exec
        .evaluator
        .evaluate(std::slice::from_ref(&k_a))
        .has_error());

    // Subsequent edits inside the recreated `sub` must be detected incrementally via the new watch!
    std::fs::write(sub.join("a.txt"), "v3-after-rewatch").unwrap();
    let fb_before = watcher.fallback_count();
    let diff2 = watcher.get_diff(&exec.evaluator, fs.as_ref());
    assert_eq!(diff2, ModifiedFileSet::Keys(vec![k_a]));
    assert_eq!(
        watcher.fallback_count(),
        fb_before,
        "post-overflow edits in recreated dir should be detected incrementally"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn watchfs_absolute_root_keys_never_watch_workspace_parent_directory() {
    let dir = tmpdir("watchfs_no_parent_escape");
    let ws_dir = dir.join("my_workspace");
    let sub_dir = ws_dir.join("pkg");
    std::fs::create_dir_all(&sub_dir).unwrap();
    std::fs::write(ws_dir.join("MODULE.bazel"), "module(name = 't')\n").unwrap();
    std::fs::write(sub_dir.join("BUILD"), "# build\n").unwrap();

    let parent_pf = PathFragment::create(&dir.to_string_lossy());
    let ws_pf = PathFragment::create(&ws_dir.to_string_lossy());
    let sub_pf = PathFragment::create(&sub_dir.to_string_lossy());

    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
    let k_module = SkyKey::FileState(
        crate::recording_fs::rooted(&ws_pf.get_child("MODULE.bazel").unwrap()).unwrap(),
    );
    let k_build = SkyKey::FileState(
        crate::recording_fs::rooted(&sub_pf.get_child("BUILD").unwrap()).unwrap(),
    );

    // 1. With root boundaries (as zel-server configures): watches `<ws>` and `<ws>/pkg`,
    //    never escapes above `<ws>` to watch `<ws>.parent()`.
    let exec_bounded = SkyframeExecutor::new(Arc::clone(&fs), ws_pf.clone());
    let watcher_bounded = Arc::new(WatchFsDiffAwareness::with_root_boundaries(
        std::slice::from_ref(&ws_pf),
    ));
    exec_bounded.set_diff_awareness(Arc::clone(&watcher_bounded) as Arc<dyn DiffAwareness>);
    let _ = exec_bounded
        .evaluator
        .evaluate(&[k_module.clone(), k_build]);
    assert!(watcher_bounded.is_directory_watched(&ws_pf));
    assert!(watcher_bounded.is_directory_watched(&sub_pf));
    assert!(
        !watcher_bounded.is_directory_watched(&parent_pf),
        "workspace parent directory {parent_pf} must never be watched"
    );

    // 2. Without root boundaries (`WatchFsDiffAwareness::new()`): AbsoluteRoot keys still
    //    must not watch `<ws>.parent()`.
    let exec_unbounded = SkyframeExecutor::new(Arc::clone(&fs), ws_pf.clone());
    let watcher_unbounded = Arc::new(WatchFsDiffAwareness::new());
    exec_unbounded.set_diff_awareness(Arc::clone(&watcher_unbounded) as Arc<dyn DiffAwareness>);
    let _ = exec_unbounded
        .evaluator
        .evaluate(std::slice::from_ref(&k_module));
    assert!(watcher_unbounded.is_directory_watched(&ws_pf));
    assert!(
        !watcher_unbounded.is_directory_watched(&parent_pf),
        "unbounded AbsoluteRoot watch must not escape to parent directory {parent_pf}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn directory_listing_state_has_its_own_function_name() {
    let key = SkyKey::DirectoryListingState(rooted(&PathFragment::create("/workspace"), "app"));
    assert_eq!(
        key.function_name(),
        SkyFunctionName::DIRECTORY_LISTING_STATE
    );
    assert_ne!(key.function_name(), SkyFunctionName::DIRECTORY_LISTING);
    assert_eq!(
        key.function_name().hermeticity(),
        FunctionHermeticity::NonHermetic
    );
}

/// A directory that looks as it did when it was listed, and was old enough then, is not listed
/// again; creating or removing an entry shows in its timestamps (or its change time).
#[cfg(unix)]
#[test]
fn directory_stamp_holds_until_an_entry_is_added_or_removed() {
    let d = std::env::temp_dir().join(format!("zel-sky-stamp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("a"), "x").unwrap();
    let fs = LocalFileSystem::new(zel_vfs::DigestHashFunction::Sha256);
    let path = PathFragment::create(&d.to_string_lossy());
    let listed = DirectoryListingStateFunction::compute_state(&fs, &path).unwrap();
    let mut stamp = listed
        .stamp
        .expect("the operating system's directory is stamped");
    // As if the directory had been listed long after its last change.
    stamp.observed_ms = stamp.mtime_ms.max(stamp.ctime_ms) + 10_000;
    assert!(stamp.still_holds(&fs, &path));
    // Too close to the last change to tell: not trusted.
    let mut racy = stamp;
    racy.observed_ms = racy.mtime_ms.max(racy.ctime_ms) + 1;
    assert!(!racy.still_holds(&fs, &path));
    // The stamp is not part of the value.
    let mut other = listed.clone();
    other.stamp = None;
    assert_eq!(listed, other);
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(d.join("b"), "y").unwrap();
    assert!(!stamp.still_holds(&fs, &path), "an added entry shows");
    let _ = std::fs::remove_dir_all(&d);
}

/// Resolver whose `prefetch_repo` only returns once two fetches are running at the same time.
struct OverlappingFetchResolver {
    inner: SimpleRepoResolver,
    fetching: std::sync::atomic::AtomicUsize,
    overlapped: std::sync::atomic::AtomicUsize,
}

impl zel_packages::lookup::RepoResolver for OverlappingFetchResolver {
    fn repo_root(&self, repo: &zel_cmdline::RepositoryName) -> Option<PathFragment> {
        self.inner.repo_root(repo)
    }

    fn prefetch_repo(&self, _repo: &zel_cmdline::RepositoryName) {
        use std::sync::atomic::Ordering::SeqCst;
        self.fetching.fetch_add(1, SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while self.fetching.load(SeqCst) < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if self.fetching.load(SeqCst) >= 2 {
            self.overlapped.fetch_add(1, SeqCst);
        }
    }

    fn mapping(&self, owner: &zel_cmdline::RepositoryName) -> zel_cmdline::RepositoryMapping {
        self.inner.mapping(owner)
    }
}

/// `evaluate_with` runs one evaluation at a time, so the repositories of packages that threads
/// load together must be fetched before the evaluation, outside it, to download at the same time.
#[test]
fn package_loads_fetch_their_repositories_concurrently() {
    let dir = tmpdir("concurrent-repo-fetch");
    let mut inner = SimpleRepoResolver::new(PathFragment::create(dir.join("ws").to_str().unwrap()));
    for r in ["r1", "r2", "r3"] {
        std::fs::create_dir_all(dir.join(r)).unwrap();
        // `r3` has no BUILD file: loading its package fails, and that failure is cached.
        if r != "r3" {
            std::fs::write(dir.join(r).join("BUILD"), "filegroup(name = \"f\")\n").unwrap();
        }
        inner.external.insert(
            r.into(),
            PathFragment::create(dir.join(r).to_str().unwrap()),
        );
        inner
            .apparent
            .insert(r.into(), zel_cmdline::RepositoryName::create(r).unwrap());
    }
    std::fs::create_dir_all(dir.join("ws")).unwrap();
    let (exec, _ws) = local_exec(&dir.join("ws"));
    exec.sync("opts-v1");
    let resolver = Arc::new(OverlappingFetchResolver {
        inner,
        fetching: Default::default(),
        overlapped: Default::default(),
    });
    let mut cfg = LoaderConfig::new(exec.recording_fs(), resolver.clone());
    cfg.package_cache = Some(exec.package_cache());
    let loader = PackageLoader::new(cfg);
    std::thread::scope(|scope| {
        for r in ["r1", "r2"] {
            let loader = &loader;
            scope.spawn(move || {
                let id = PackageIdentifier::create_unvalidated(
                    zel_cmdline::RepositoryName::create(r).unwrap(),
                    PathFragment::empty(),
                );
                assert!(loader.load_package(&id).is_ok());
            });
        }
    });
    assert_eq!(
        resolver
            .overlapped
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "both repositories were fetched at the same time"
    );
    // A package the graph already holds, a cached failure included, is answered without
    // evaluating, so its repository is not fetched (or revalidated) again for it.
    let fetched = || resolver.fetching.load(std::sync::atomic::Ordering::SeqCst);
    let broken = PackageIdentifier::create_unvalidated(
        zel_cmdline::RepositoryName::create("r3").unwrap(),
        PathFragment::empty(),
    );
    assert!(exec.package_cache().load(&loader, &broken).is_err());
    assert_eq!(fetched(), 3);
    assert!(exec.package_cache().load(&loader, &broken).is_err());
    assert_eq!(fetched(), 3, "a cached failure does not fetch again");
}

/// The piece loads of a lazily expanded package fetch their repositories the same way, and a
/// piece the graph already holds is not fetched for again.
#[test]
fn piece_loads_fetch_their_repositories_concurrently() {
    let dir = tmpdir("concurrent-piece-repo-fetch");
    let mut inner = SimpleRepoResolver::new(PathFragment::create(dir.join("ws").to_str().unwrap()));
    for r in ["r1", "r2"] {
        std::fs::create_dir_all(dir.join(r)).unwrap();
        std::fs::write(dir.join(r).join("BUILD"), "filegroup(name = \"f\")\n").unwrap();
        inner.external.insert(
            r.into(),
            PathFragment::create(dir.join(r).to_str().unwrap()),
        );
        inner
            .apparent
            .insert(r.into(), zel_cmdline::RepositoryName::create(r).unwrap());
    }
    std::fs::create_dir_all(dir.join("ws")).unwrap();
    let (exec, _ws) = local_exec(&dir.join("ws"));
    exec.sync("opts-v1");
    let resolver = Arc::new(OverlappingFetchResolver {
        inner,
        fetching: Default::default(),
        overlapped: Default::default(),
    });
    let mut cfg = LoaderConfig::new(exec.recording_fs(), resolver.clone());
    cfg.package_cache = Some(exec.package_cache());
    cfg.lazy_macro_expansion_packages = vec!["*".to_string()];
    let loader = PackageLoader::new(cfg);
    let load = |r: &str| {
        let id = PackageIdentifier::create_unvalidated(
            zel_cmdline::RepositoryName::create(r).unwrap(),
            PathFragment::empty(),
        );
        loader.load_package_for_target(&id, "f").is_ok()
    };
    std::thread::scope(|scope| {
        for r in ["r1", "r2"] {
            let load = &load;
            scope.spawn(move || assert!(load(r)));
        }
    });
    let count = |c: &std::sync::atomic::AtomicUsize| c.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        count(&resolver.overlapped),
        2,
        "both repositories were fetched at the same time"
    );
    assert_eq!(count(&resolver.fetching), 2);
    // A clean piece is answered without fetching again.
    assert!(load("r1"));
    assert!(load("r2"));
    assert_eq!(count(&resolver.fetching), 2, "a clean piece does not fetch");
}
