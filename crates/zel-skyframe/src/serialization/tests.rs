use super::*;
use crate::executor::SkyframeExecutor;
use crate::frontier::FrontierNodeVersion;
use std::sync::Arc;
use zel_analysis::BuildConfigurationKey;
use zel_cmdline::{Label, PackageIdentifier};
use zel_packages::{LoaderConfig, PackageLoader, SimpleRepoResolver};
use zel_rules::{AnalysisConfig, TargetResolver};
use zel_vfs::{FileSystem, LocalFileSystem, PathFragment};

fn tmpdir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("zel-ser-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn write_old(path: &std::path::Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
    // Non-racy mtime so digests are trusted.
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

struct Session {
    exec: Arc<SkyframeExecutor>,
    resolver: Arc<TargetResolver>,
    ws: PathFragment,
}

fn session(dir: &std::path::Path) -> Session {
    let ws = PathFragment::create(dir.to_str().unwrap());
    let raw: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
    let exec = SkyframeExecutor::new(raw, ws.clone());
    exec.sync("opts");
    let mut cfg = LoaderConfig::new(
        exec.recording_fs(),
        Arc::new(SimpleRepoResolver::new(ws.clone())),
    );
    cfg.package_cache = Some(exec.package_cache());
    let resolver = TargetResolver::new(PackageLoader::new(cfg), AnalysisConfig::new());
    Session { exec, resolver, ws }
}

/// `Debug` rendering with process-local numbering (host handles, depset ids) blanked out, so two
/// processes' views of the same target compare equal.
fn canonical(ct: &zel_analysis::ConfiguredTarget) -> String {
    let debug = format!("{ct:?}");
    let mut out = String::with_capacity(debug.len());
    let bytes = debug.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // `Host("kind", "123")` -> `Host("kind", "#")`, `id: 123` -> `id: #`.
        let rest = &debug[i..];
        let digits_after = |prefix: &str| -> Option<usize> {
            let tail = rest.strip_prefix(prefix)?;
            let n = tail.bytes().take_while(u8::is_ascii_digit).count();
            (n > 0).then_some(prefix.len() + n)
        };
        if let Some(n) = digits_after("id: ") {
            out.push_str("id: #");
            i += n;
        } else if rest.starts_with("\", \"") {
            if let Some(n) = digits_after("\", \"") {
                out.push_str("\", \"#");
                i += n;
            } else {
                out.push(bytes[i] as char);
                i += 1;
            }
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

fn version() -> FrontierNodeVersion {
    FrontierNodeVersion::new("cfg", vec![1], 1, "test", false, None)
}

fn relocator(ws: &PathFragment) -> PathRelocator {
    PathRelocator {
        workspace_root: ws.clone(),
        external_root: None,
    }
}

fn analyze(session: &Session, label: &str) -> Arc<zel_analysis::ConfiguredTarget> {
    session
        .resolver
        .analyze(
            &Label::parse_canonical(label).unwrap(),
            &BuildConfigurationKey::default(),
        )
        .unwrap()
}

fn upload(
    session: &Session,
    store: &Arc<InMemoryFingerprintValueStore>,
    is_active: &dyn Fn(&zel_rules::resolver::AnalysisKey) -> bool,
) -> UploadSummary {
    let graph = session.exec.evaluator.snapshot_graph();
    FrontierSerializer::new(store.clone(), version(), relocator(&session.ws)).serialize_and_upload(
        &session.resolver,
        &graph,
        is_active,
    )
}

fn retriever(
    session: &Session,
    store: &Arc<InMemoryFingerprintValueStore>,
) -> Arc<SkyValueRetriever> {
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
    SkyValueRetriever::new(
        store.clone(),
        version(),
        Arc::new(FileSystemStateProvider::new(fs, relocator(&session.ws))),
    )
}

fn workspace(name: &str) -> std::path::PathBuf {
    let dir = tmpdir(name);
    write_old(&dir.join("a/x.txt"), "x");
    write_old(
        &dir.join("a/BUILD"),
        "filegroup(name = \"a\", srcs = [\"x.txt\"], visibility = [\"//visibility:public\"])\n",
    );
    write_old(
        &dir.join("b/BUILD"),
        "filegroup(name = \"b\", srcs = [\"//a:a\"], visibility = [\"//visibility:public\"])\n",
    );
    dir
}

#[test]
fn analysis_nodes_roundtrip_through_the_store_and_restore_without_reanalysis() {
    let dir = workspace("roundtrip");
    let producer = session(&dir);
    let original = analyze(&producer, "//b:b");
    let store = InMemoryFingerprintValueStore::new();
    let summary = upload(&producer, &store, &|_| false);
    // `//b:b`, `//a:a` and the source file target `//a:x.txt`.
    assert_eq!(summary.uploaded, 3, "{summary:?}");
    assert_eq!(store.len(), 3);

    // A fresh server: nothing in memory, only the store and the file system.
    let consumer = session(&dir);
    let retriever = retriever(&consumer, &store);
    consumer
        .resolver
        .set_analysis_cache(Some(retriever.clone()));
    let restored = analyze(&consumer, "//b:b");
    assert_eq!(canonical(&restored), canonical(&original));
    assert_eq!(retriever.stats().hits, 3);
    assert_eq!(retriever.stats().misses, 0);
    // `//a:a` was restored, so its package was never loaded by this resolver.
    assert_eq!(consumer.exec.package_loads(), 1);
    assert_eq!(consumer.resolver.analyzed_count(), 3);
    assert!(retriever.store_stats().entries_found >= 3);
}

#[test]
fn changed_dependency_files_invalidate_dependents_transitively() {
    let dir = workspace("stale");
    let producer = session(&dir);
    analyze(&producer, "//b:b");
    let store = InMemoryFingerprintValueStore::new();
    upload(&producer, &store, &|_| false);

    // Edit the dependency's BUILD file; `//b:b`'s own files are untouched.
    write_old(
        &dir.join("a/BUILD"),
        "filegroup(name = \"a\", srcs = [\"x.txt\", \"y.txt\"], visibility = [\"//visibility:public\"])\n",
    );
    write_old(&dir.join("a/y.txt"), "y");
    let consumer = session(&dir);
    let retriever = retriever(&consumer, &store);
    consumer
        .resolver
        .set_analysis_cache(Some(retriever.clone()));
    let fresh = analyze(&consumer, "//b:b");
    assert_eq!(
        retriever.stats().hits,
        0,
        "stale closure must not be restored"
    );
    assert!(retriever.stats().misses >= 1);
    let a = analyze(&consumer, "//a:a");
    assert_eq!(
        a.default_info.files.len(),
        2,
        "local analysis sees the edit"
    );
    assert_eq!(fresh.label.canonical_form(), "//b:b");
    assert!(consumer.exec.package_loads() >= 2);
}

#[test]
fn active_nodes_are_not_uploaded_and_block_dependents_only_when_depended_on() {
    let dir = workspace("active");
    let producer = session(&dir);
    analyze(&producer, "//b:b");
    let store = InMemoryFingerprintValueStore::new();
    // `//b:b` is "active" (being edited); its dependency is the frontier.
    let summary = upload(&producer, &store, &|key| key.0 == "//b:b");
    assert_eq!(summary.uploaded, 2, "{summary:?}");
    assert_eq!(summary.skipped_active, 1);

    write_old(
        &dir.join("b/BUILD"),
        "filegroup(name = \"b\", srcs = [\"//a:a\"], tags = [\"changed\"], visibility = [\"//visibility:public\"])\n",
    );
    let consumer = session(&dir);
    let retriever = retriever(&consumer, &store);
    consumer
        .resolver
        .set_analysis_cache(Some(retriever.clone()));
    analyze(&consumer, "//b:b");
    // The active target is analyzed locally; its frontier dependency comes from the cache.
    assert_eq!(
        retriever.stats().hits,
        2,
        "//a:a and its source file target"
    );
}

#[test]
fn version_changes_make_entries_unreachable() {
    let dir = workspace("version");
    let producer = session(&dir);
    analyze(&producer, "//b:b");
    let store = InMemoryFingerprintValueStore::new();
    upload(&producer, &store, &|_| false);

    let consumer = session(&dir);
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
    let other = SkyValueRetriever::new(
        store,
        FrontierNodeVersion::new("different-config", vec![1], 1, "test", false, None),
        Arc::new(FileSystemStateProvider::new(fs, relocator(&consumer.ws))),
    );
    consumer.resolver.set_analysis_cache(Some(other.clone()));
    analyze(&consumer, "//b:b");
    assert_eq!(other.stats().hits, 0);
    assert_eq!(other.miss_reason(&("//b:b".into(), String::new())), None);
}

#[test]
fn corrupt_or_foreign_entries_are_misses_not_errors() {
    let dir = workspace("corrupt");
    let producer = session(&dir);
    analyze(&producer, "//b:b");
    let store = InMemoryFingerprintValueStore::new();
    upload(&producer, &store, &|_| false);

    // Overwrite every entry with garbage and with another node's entry.
    let consumer = session(&dir);
    let retriever = retriever(&consumer, &store);
    let key_b = analyze(&producer, "//b:b");
    let keys = producer.resolver.analysis_keys();
    assert_eq!(keys.len(), 3);
    for key in &keys {
        let fp = node_fingerprint(&version(), key);
        store.put(&fp, b"not an entry").unwrap();
    }
    consumer
        .resolver
        .set_analysis_cache(Some(retriever.clone()));
    let restored = analyze(&consumer, "//b:b");
    assert_eq!(restored.label, key_b.label);
    assert_eq!(retriever.stats().hits, 0);
    assert!(retriever.stats().errors >= 1);
    assert_eq!(
        consumer.resolver.analyzed_count(),
        3,
        "fell back to analysis"
    );
}

#[test]
fn directory_listing_fingerprint_ignores_order_but_not_content() {
    use crate::{DirectoryListingStateValue, EntryKind};
    let a = DirectoryListingStateValue {
        exists: true,
        entries: vec![
            ("a".into(), EntryKind::File),
            ("b".into(), EntryKind::Directory),
        ],
        stamp: None,
    };
    let reordered = DirectoryListingStateValue {
        exists: true,
        entries: vec![
            ("b".into(), EntryKind::Directory),
            ("a".into(), EntryKind::File),
        ],
        stamp: None,
    };
    let changed = DirectoryListingStateValue {
        exists: true,
        entries: vec![("a".into(), EntryKind::File)],
        stamp: None,
    };
    assert_eq!(
        directory_listing_fingerprint(&a),
        directory_listing_fingerprint(&reordered)
    );
    assert_ne!(
        directory_listing_fingerprint(&a),
        directory_listing_fingerprint(&changed)
    );
}

#[test]
fn path_relocation_is_stable_across_checkouts() {
    let one = PathRelocator {
        workspace_root: PathFragment::create("/home/a/ws"),
        external_root: Some(PathFragment::create("/home/a/ob/external")),
    };
    let two = PathRelocator {
        workspace_root: PathFragment::create("/srv/b/checkout"),
        external_root: Some(PathFragment::create("/var/ob/external")),
    };
    for (path, root) in [
        ("/home/a/ws/pkg/BUILD", DependencyRoot::Workspace),
        (
            "/home/a/ob/external/rules_cc+/cc/BUILD",
            DependencyRoot::External,
        ),
        ("/usr/include/stdio.h", DependencyRoot::Absolute),
    ] {
        let (got_root, relative) = one.relocate(&PathFragment::create(path));
        assert_eq!(got_root, root);
        let back = two.resolve(got_root, &relative).unwrap();
        match root {
            DependencyRoot::Workspace => {
                assert!(back.path_string().starts_with("/srv/b/checkout/"))
            }
            DependencyRoot::External => {
                assert!(back.path_string().starts_with("/var/ob/external/"))
            }
            DependencyRoot::Absolute => assert_eq!(back.path_string(), path),
        }
    }
}

#[test]
fn package_identifier_helper_is_available() {
    // Guards the re-exported identifier type used in dependency collection.
    assert!(PackageIdentifier::create_in_main_repo("a").is_ok());
}

#[cfg(unix)]
#[test]
fn content_dependencies_follow_symlinks() {
    let dir = workspace("content-dependency");
    std::fs::write(dir.join("real.scl"), "one").unwrap();
    std::os::unix::fs::symlink(dir.join("real.scl"), dir.join("link.scl")).unwrap();
    let relocator = relocator(&PathFragment::create(dir.to_str().unwrap()));
    let provider = FileSystemStateProvider::new(Arc::new(LocalFileSystem::default()), relocator);
    let dep = FileDependency {
        root: DependencyRoot::Workspace,
        relative: "link.scl".into(),
        kind: DependencyKind::FileContent,
        fingerprint: Vec::new(),
    };
    let before = provider.current_fingerprint(&dep).unwrap();
    std::fs::write(dir.join("real.scl"), "two").unwrap();
    assert_ne!(before, provider.current_fingerprint(&dep).unwrap());
}

#[test]
fn external_root_wins_when_output_base_is_inside_the_workspace() {
    let relocator = PathRelocator {
        workspace_root: PathFragment::create("/home/a/ws"),
        external_root: Some(PathFragment::create("/home/a/ws/out/external")),
    };
    let (root, relative) = relocator.relocate(&PathFragment::create("/home/a/ws/out/external/r/x"));
    assert_eq!(root, DependencyRoot::External);
    assert_eq!(relative, "r/x");
    let (root, _) = relocator.relocate(&PathFragment::create("/home/a/ws/pkg/BUILD"));
    assert_eq!(root, DependencyRoot::Workspace);
}
