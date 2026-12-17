//! The `@bazel_tools//tools/build_defs/repo` rules are Starlark in Bazel; zel must run the real embedded files
//! (no native re-implementations).
use std::path::Path;

fn embedded(path: &str) -> String {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../zel-bazel-tools/resources/tools/build_defs/repo");
    std::fs::read_to_string(dir.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

#[test]
fn embedded_repo_bzl_files_are_the_real_ones() {
    let utils = embedded("utils.bzl");
    for f in [
        "def parse_netrc",
        "def read_netrc",
        "def use_netrc",
        "def get_auth",
        "def patch(",
        "def update_attrs",
        "def workspace_and_buildfile",
        "def maybe",
        "def read_user_netrc",
        "def download_remote_files",
    ] {
        assert!(utils.contains(f), "utils.bzl is missing {f}");
    }
    assert!(embedded("http.bzl").contains("http_archive = repository_rule("));
    assert!(embedded("git.bzl").contains("git_repository = repository_rule("));
    assert!(embedded("local.bzl").contains("local_repository = repository_rule("));
    assert!(embedded("git_worker.bzl").contains("def git_repo("));
    assert!(embedded("cache.bzl").contains("def get_default_canonical_id"));
}

#[test]
fn no_native_repo_reimplementation_remains() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    assert!(!src.join("native_repos.rs").exists());
    for f in ["rt.rs", "fetch.rs", "session.rs"] {
        let t = std::fs::read_to_string(src.join(f)).unwrap();
        assert!(
            !t.contains("native_repo_rule") && !t.contains("native_repos::"),
            "{f} still references native repo rules"
        );
    }
}

#[test]
fn embedded_repo_bzl_equals_the_bazel_9_3_2_reference_files() {
    // The embedded `@bazel_tools//tools/build_defs/repo/*.bzl` are the 9.3.2 sources (scripts/sync_bazel_tools.sh);
    // the fixture holds the files a real 9.3.2 server materializes.
    let d = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bazel_9.3.2_repo_bzl");
    let embedded = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../zel-bazel-tools/resources/tools/build_defs/repo");
    for f in [
        "http.bzl",
        "git.bzl",
        "utils.bzl",
        "local.bzl",
        "cache.bzl",
        "git_worker.bzl",
        "jvm.bzl",
        "java.bzl",
    ] {
        assert!(d.join(f).is_file(), "{f}");
        assert_eq!(
            std::fs::read(d.join(f)).unwrap(),
            std::fs::read(embedded.join(f)).unwrap(),
            "{f} differs from the embedded copy"
        );
    }
}

#[test]
fn embedded_bzlmod_helpers_parse_registry_and_extension_artifacts() {
    let source = std::str::from_utf8(
        zel_bazel_tools::read("src/tools/bzlmod/utils.bzl").expect("embedded bzlmod helpers"),
    )
    .unwrap();
    let source = source.replace(
            "load(\":blazel_utils.bzl\", _get_canonical_repo_name = \"get_canonical_repo_name\", _get_repo_root = \"get_repo_root\")",
            "_get_canonical_repo_name = None\n_get_repo_root = None",
        );
    let mut ctx = zel_starlark::EvalContext::default();
    ctx.eval_str(&source).unwrap();
    ctx.eval_str(
            r#"
def read(path):
    if path == "./tempfile":
        return '{"integrity":"sha256-src","url":"https://example/archive","patches":{"fix.patch":"sha256-patch"},"overlay":{"BUILD":"sha256-overlay"}}'
    return '{"registryFileHashes":{"https://bcr.bazel.build/modules/foo/1/source.json":"abc","https://bcr.bazel.build/modules/foo/1/MODULE.bazel":"def","https://bcr.bazel.build/modules/platforms/1/source.json":"ghi","https://bcr.bazel.build/modules/bazel_tools/1/source.json":"jkl"},"moduleExtensions":{"@@rules_x+//:ext.bzl%ext":{"general":{"generatedRepoSpecs":{"one":{"ruleClassName":"@repo//:http.bzl%http_archive","attributes":{"urls":["https://example/one"],"sha256":"one"}},"two":{"repoRuleId":"@repo//:http.bzl%http_file","attributes":{"url":"https://example/two","integrity":"two"}}}},"os:linux":{"generatedRepoSpecs":{"three":{"repoRuleId":"@repo//:http.bzl%http_jar","attributes":{"url":"https://example/three","sha256":"three"}}}}},"//:root.bzl%root":{"general":{"generatedRepoSpecs":{"local":{"ruleClassName":"@repo//:http.bzl%http_jar","attributes":{"urls":["https://example/root-first","https://example/root-second"],"url":"https://ignored/root","integrity":"root"}}}}}}}'
def delete(path):
    pass
def download(url, output, executable, sha256):
    if url != "https://bcr.bazel.build/modules/foo/1/source.json" or sha256 != "abc":
        fail("unexpected download")
mock = struct(read = read, delete = delete, download = download)
registry = parse_registry_files(mock, "lock", ["ignored_module_file"])
if len(registry) != 4 or registry[1]["sha256"] != "def":
    fail("incorrect registry files: %s" % registry)
if parse_bazel_module_repos(mock, "lock") != ["foo+", "platforms", "bazel_tools"]:
    fail("incorrect module repos")
artifacts = parse_http_artifacts(mock, "lock", ["foo+", "rules_x++ext+one", "rules_x++ext+two", "rules_x++ext+three", "+root+local"])
expected = [
    {"integrity": "sha256-src", "url": "https://example/archive"},
    {"integrity": "sha256-patch", "url": "https://bcr.bazel.build/modules/foo/1/patches/fix.patch"},
    {"integrity": "sha256-overlay", "url": "https://bcr.bazel.build/modules/foo/1/overlay/BUILD"},
    {"sha256": "one", "integrity": None, "url": "https://example/one"},
    {"sha256": None, "integrity": "two", "url": "https://example/two"},
    {"sha256": "three", "integrity": None, "url": "https://example/three"},
    {"sha256": None, "integrity": "root", "url": "https://example/root-first"},
]
if artifacts != expected:
    fail("incorrect artifacts: %s" % artifacts)
"#,
        )
        .unwrap();
    let err = ctx
        .eval_str("parse_http_artifacts(mock, 'lock', ['missing'])")
        .unwrap_err();
    assert!(err.0.contains("Could not find all required repos"), "{err}");
}
