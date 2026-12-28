//! Bazel's Starlark builtins (`@_builtins`): the real `builtins_bzl` tree embedded in
//! `zel-bazel-tools`, evaluated by this loader. Its `exports.bzl` yields `exported_toplevels`
//! (`cc_common`, `java_common`, `apple_common`, `py_internal`, ...), which are injected as
//! predeclared symbols of every `.bzl` file (mirrors `StarlarkBuiltinsFunction.java`).

use crate::lookup::RepoResolver;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zel_cmdline::{RepositoryMapping, RepositoryName};
use zel_starlark::{StructValue, Value};
use zel_vfs::PathFragment;

pub(crate) const BUILTINS_REPO: &str = "_builtins";

/// Methods of `_builtins.internal.cc_common` (`CcModule.java`).
pub(crate) const CC_COMMON_NATIVES: &[&str] = &[
    "get_tool_for_action",
    "get_execution_requirements",
    "action_is_enabled",
    "get_memory_inefficient_command_line",
    "get_environment_variables",
    "empty_variables",
    "legacy_cc_flags_make_variable_do_not_use",
    "check_experimental_cc_shared_library",
    "incompatible_disable_objc_library_transition",
    "add_go_exec_groups_to_binary_rules",
    "get_tool_requirement_for_action",
    "create_compile_action",
    "implementation_deps_allowed_by_allowlist",
    "register_swig_action",
    "do_not_use_tools_cpp_compiler_present",
];

/// Methods of `_builtins.internal.py_builtins` (`PyBuiltins.java`), not yet ported.
const PY_BUILTINS_NATIVES: &[&str] = &[
    "add_py_extra_pseudo_action",
    "are_action_listeners_enabled",
    "copy_without_caching",
    "create_repo_mapping_manifest",
    "create_sources_only_manifest",
    "declare_constant_metadata_file",
    "expand_location_and_make_variables",
    "get_current_os_name",
    "get_label_repo_runfiles_path",
    "get_rule_name",
    "is_bzlmod_enabled",
    "is_singleton_depset",
    "merge_runfiles_with_generated_inits_empty_files_supplier",
    "regex_match",
];

/// Methods of `_builtins.internal.java_common_internal_do_not_use` (`JavaCommonInternal`),
/// not yet ported.
const JAVA_COMMON_INTERNAL_NATIVES: &[&str] = &[
    "create_compilation_action",
    "create_header_compilation_action",
    "create_jvm_compile_action",
    "_check_java_toolchain_is_declared_on_rule",
    "check_provider_instances",
    "collect_native_deps_dirs",
    "expand_java_opts",
    "get_runtime_classpath_for_archive",
    "_google_legacy_api_enabled",
    "incompatible_disable_non_executable_java_binary",
    "_incompatible_java_info_merge_runtime_module_flags",
    "target_kind",
];

fn mk_struct(fields: Vec<(&str, Value)>) -> Value {
    Value::Struct(Arc::new(StructValue::new(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )))
}

fn stubs(ns: &str, names: &[&str]) -> Value {
    mk_struct(
        names
            .iter()
            .map(|n| {
                (
                    *n,
                    Value::BuiltinFunction(format!("host:builtins.{ns}.{n}")),
                )
            })
            .collect(),
    )
}

/// The `_builtins` module visible to builtins files: `internal` natives, `toplevel` (the
/// predeclared symbols before overriding) and `native`.
pub(crate) fn builtins_module(predeclared: &BTreeMap<String, Value>) -> Value {
    let mut cc_common_fields: BTreeMap<String, Value> = CC_COMMON_NATIVES
        .iter()
        .map(|n| {
            (
                (*n).to_string(),
                Value::BuiltinFunction(format!("host:builtins.cc_common.{n}")),
            )
        })
        .collect();
    cc_common_fields.insert(
        "do_not_use_tools_cpp_compiler_present".to_string(),
        Value::None,
    );
    let internal = mk_struct(vec![
        ("cc_internal", zel_builtins::cc_internal::internal_struct()),
        (
            "cc_common",
            Value::Struct(Arc::new(StructValue::new(cc_common_fields))),
        ),
        (
            "apple_common",
            mk_struct(vec![
                (
                    "DottedVersion",
                    Value::Provider {
                        name: "DottedVersion".into(),
                    },
                ),
                (
                    "dotted_version",
                    Value::BuiltinFunction("host:builtins.apple_common.dotted_version".into()),
                ),
                ("platform", apple_platform_enum()),
            ]),
        ),
        ("py_builtins", stubs("py_builtins", PY_BUILTINS_NATIVES)),
        (
            "java_common_internal_do_not_use",
            stubs(
                "java_common_internal_do_not_use",
                JAVA_COMMON_INTERNAL_NATIVES,
            ),
        ),
    ]);
    let toplevel = Value::Struct(Arc::new(StructValue::new(predeclared.clone())));
    let native = predeclared.get("native").cloned().unwrap_or(Value::None);
    mk_struct(vec![
        ("internal", internal),
        (
            "get_flag",
            Value::BuiltinFunction("host:builtins.get_flag".into()),
        ),
        ("toplevel", toplevel),
        ("native", native),
    ])
}

fn builtins_hash() -> u64 {
    static HASH: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *HASH.get_or_init(|| {
        let mut h: u64 = 0xcbf29ce484222325;
        for (p, b) in zel_bazel_tools::builtins_files() {
            for byte in p.bytes().chain(b.iter().copied()) {
                h ^= byte as u64;
                h = h.wrapping_mul(0x100000001b3);
            }
        }
        h
    })
}

static INSTALL_BASE: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

/// Registers the server's install base (`<output_user_root>/install/<md5>`), under which the
/// `@_builtins` tree is unpacked, as Bazel unpacks its embedded files into the install base. Unlike
/// the system temp directory it is private to the user and not subject to temp cleaners.
pub fn set_install_base(p: &Path) {
    *INSTALL_BASE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(p.to_path_buf());
}

/// Directory that contains the unpacked tree: the registered install base, otherwise a private
/// per-user directory under the system temp directory.
fn unpack_root() -> Result<PathBuf, String> {
    let registered = INSTALL_BASE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(ib) = registered {
        std::fs::create_dir_all(&ib)
            .map_err(|e| format!("cannot create install base {}: {e}", ib.display()))?;
        return Ok(ib);
    }
    private_temp_root()
}

/// `<tmp>/zel-builtins-<uid>`, created mode 0700. The name is predictable and `/tmp` is shared, so
/// an existing directory is only accepted if it is a real directory owned by this user that nobody
/// else can write to.
#[cfg(unix)]
fn private_temp_root() -> Result<PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let root = std::env::temp_dir().join(format!("zel-builtins-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&root) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("cannot create {}: {e}", root.display())),
    }
    let md = std::fs::symlink_metadata(&root)
        .map_err(|e| format!("cannot stat {}: {e}", root.display()))?;
    if !md.is_dir() || md.uid() != uid || md.mode() & 0o022 != 0 {
        return Err(format!(
            "{} exists but is not a directory owned by the current user that only they can \
             write to; refusing to unpack the built-in Starlark rules there",
            root.display()
        ));
    }
    Ok(root)
}

#[cfg(not(unix))]
fn private_temp_root() -> Result<PathBuf, String> {
    // The Windows temp directory is already per-user.
    let root = std::env::temp_dir().join("zel-builtins");
    std::fs::create_dir_all(&root).map_err(|e| format!("cannot create {}: {e}", root.display()))?;
    Ok(root)
}

/// Whether every file of `entries` is present under `dir` as a regular file of the expected size.
/// A single marker file is not enough: a temp cleaner can remove some files and keep others.
fn is_complete(dir: &Path, entries: &[(&str, &[u8])]) -> bool {
    entries.iter().all(|(rel, bytes)| {
        std::fs::symlink_metadata(dir.join(rel))
            .is_ok_and(|m| m.is_file() && m.len() == bytes.len() as u64)
    })
}

/// Makes `dir` a complete copy of `entries`, repairing a missing, partial or damaged tree
/// (`ExtractData` in Bazel's `archive_utils.cc`). A fresh copy is written to a sibling staging
/// directory first. If `dir` is absent (or an empty skeleton) the staging directory is renamed into
/// place atomically. If `dir` is a damaged tree, only the bad files are replaced, each by an atomic
/// rename: nothing another server may be reading is ever removed, so concurrent repairs converge.
fn ensure_unpacked(
    dir: &Path,
    entries: &[(&str, &[u8])],
    write: &dyn Fn(&Path) -> Result<(), String>,
) -> Result<(), String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut last_err = String::new();
    for _ in 0..5 {
        if is_complete(dir, entries) {
            return Ok(());
        }
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut name = dir.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".tmp.{}.{seq}", std::process::id()));
        let stage = zel_util::scratch::ScratchPath::new(dir.with_file_name(name));
        write(stage.path())?;
        // Anything that is not a real directory (a stray file or symlink) is in the way.
        if std::fs::symlink_metadata(dir).is_ok_and(|m| !m.is_dir()) {
            if let Err(e) = std::fs::remove_file(dir) {
                last_err = format!("cannot remove {}: {e}", dir.display());
                continue;
            }
        }
        // Renaming onto a missing or empty directory succeeds; onto a non-empty one it fails and
        // the bad files are replaced individually below.
        match std::fs::rename(stage.path(), dir) {
            Ok(()) => {
                stage.persist();
                return Ok(());
            }
            Err(e) => {
                last_err = format!(
                    "cannot rename {} to {}: {e}",
                    stage.path().display(),
                    dir.display()
                )
            }
        }
        for (rel, bytes) in entries {
            let dest = dir.join(rel);
            let ok = std::fs::symlink_metadata(&dest)
                .is_ok_and(|m| m.is_file() && m.len() == bytes.len() as u64);
            if ok {
                continue;
            }
            if let Some(parent) = dest.parent() {
                // A stray file or (dangling) symlink where a directory belongs blocks
                // `create_dir_all`; remove it so the directory can be created.
                for anc in parent.ancestors().take_while(|a| a.starts_with(dir)) {
                    if std::fs::symlink_metadata(anc).is_ok_and(|m| !m.is_dir()) {
                        let _ = std::fs::remove_file(anc);
                    }
                }
                if let Err(e) = std::fs::create_dir_all(parent) {
                    last_err = format!("cannot create {}: {e}", parent.display());
                    break;
                }
            }
            if std::fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir()) {
                let _ = std::fs::remove_dir_all(&dest);
            }
            if let Err(e) = std::fs::rename(stage.path().join(rel), &dest) {
                last_err = format!("cannot replace {}: {e}", dest.display());
                break;
            }
        }
    }
    if is_complete(dir, entries) {
        return Ok(());
    }
    Err(format!(
        "failed to unpack the built-in Starlark rules into {}: {last_err}",
        dir.display()
    ))
}

/// Directory holding the unpacked `@_builtins` tree, repaired first if it is missing or damaged.
/// The error says why unpacking failed.
pub(crate) fn materialize() -> Result<PathFragment, String> {
    materialize_in(&unpack_root()?)
}

fn materialize_in(root: &Path) -> Result<PathFragment, String> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let dir = root.join(format!("builtins-{:016x}", builtins_hash()));
    let entries = zel_bazel_tools::builtins_files();
    if !is_complete(&dir, entries) {
        let _guard = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_unpacked(&dir, entries, &|d| {
            zel_bazel_tools::materialize_builtins(d).map_err(|e| e.to_string())
        })?;
    }
    Ok(PathFragment::create(&dir.to_string_lossy()))
}

/// Resolver decorator that serves the `@_builtins` repository.
pub(crate) struct BuiltinsResolver {
    pub inner: Arc<dyn RepoResolver>,
    pub root: PathFragment,
}

/// Apparent repository dependencies declared in `@bazel_tools`'s `MODULE.tools`.
const BAZEL_TOOLS_DEFAULT_REPOS: &[(&str, &str)] = &[
    ("bazel_tools", "bazel_tools"),
    ("rules_license", "rules_license"),
    ("buildozer", "buildozer"),
    ("platforms", "platforms"),
    ("zlib", "zlib"),
    ("local_config_xcode", "local_config_xcode"),
    ("local_jdk", "local_jdk"),
    ("remote_java_tools", "remote_java_tools"),
    ("remote_coverage_tools", "remote_coverage_tools"),
    ("buildozer_binary", "buildozer_binary"),
    ("com_google_protobuf", "protobuf"),
    ("rules_java", "rules_java"),
    ("rules_cc", "rules_cc"),
    ("rules_python", "rules_python"),
    ("rules_shell", "rules_shell"),
    ("apple_support", "apple_support"),
    ("local_config_winsdk", "local_config_winsdk"),
];

impl RepoResolver for BuiltinsResolver {
    fn repo_root(&self, repo: &RepositoryName) -> Option<PathFragment> {
        self.resolve_repo_root(repo).ok()
    }

    fn resolve_repo_root(
        &self,
        repo: &RepositoryName,
    ) -> Result<PathFragment, crate::lookup::RepoRootError> {
        if !repo.is_visible() {
            return Err(crate::lookup::RepoRootError::NotFound);
        }
        if repo.name() == BUILTINS_REPO {
            return Ok(self.root.clone());
        }
        self.inner.resolve_repo_root(repo)
    }

    fn prefetch_repo(&self, repo: &RepositoryName) {
        if repo.name() != BUILTINS_REPO {
            self.inner.prefetch_repo(repo);
        }
    }

    fn can_prefetch_concurrently(&self) -> bool {
        self.inner.can_prefetch_concurrently()
    }

    fn mapping(&self, owner: &RepositoryName) -> RepositoryMapping {
        if owner.name() == BUILTINS_REPO {
            let mut m: HashMap<String, RepositoryName> = BAZEL_TOOLS_DEFAULT_REPOS
                .iter()
                .map(|(apparent, canon)| {
                    (
                        (*apparent).to_string(),
                        RepositoryName::create_unvalidated(*canon),
                    )
                })
                .collect();
            for (apparent, canon) in self.inner.mapping(&RepositoryName::bazel_tools()).entries() {
                m.insert(apparent.clone(), canon.clone());
            }
            m.insert(String::new(), RepositoryName::main());
            m.insert(BUILTINS_REPO.to_string(), owner.clone());
            return RepositoryMapping::new(m, owner.clone());
        }
        if owner.name() == "bazel_tools" {
            let inner_map = self.inner.mapping(owner);
            let has_bazel_tools = inner_map.entries().any(|(k, _)| k == "bazel_tools");
            if !has_bazel_tools && !inner_map.is_fallback() {
                let mut m: HashMap<String, RepositoryName> = BAZEL_TOOLS_DEFAULT_REPOS
                    .iter()
                    .map(|(apparent, canon)| {
                        (
                            (*apparent).to_string(),
                            RepositoryName::create_unvalidated(*canon),
                        )
                    })
                    .collect();
                for (apparent, canon) in inner_map.entries() {
                    m.insert(apparent.clone(), canon.clone());
                }
                return RepositoryMapping::new(m, owner.clone());
            }
            return inner_map;
        }
        self.inner.mapping(owner)
    }

    fn module_name_and_version(&self, repo: &RepositoryName) -> Option<(String, String)> {
        self.inner.module_name_and_version(repo)
    }

    fn root_module_repo_name(&self) -> Option<String> {
        self.inner.root_module_repo_name()
    }

    fn autoload_module_repo(&self, module_name: &str, repo_name: &str) -> Option<RepositoryName> {
        self.inner.autoload_module_repo(module_name, repo_name)
    }
}

/// `apple_common.platform`: the `ApplePlatform` constants (`AppleCommon.java`), each with
/// `name`, `name_in_plist`, `platform_type` and `is_device`.
pub(crate) fn apple_platform_enum() -> Value {
    let plat = |name: &str, plist: &str, ptype: &str, is_device: bool| {
        (
            name.to_string(),
            Value::Struct(Arc::new(StructValue::new_builtin(
                [
                    ("name", Value::String(name.to_string())),
                    ("name_in_plist", Value::String(plist.to_string())),
                    ("platform_type", Value::String(ptype.to_string())),
                    ("is_device", Value::Bool(is_device)),
                ]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
                "apple_platform",
            ))),
        )
    };
    Value::Struct(Arc::new(StructValue::new(
        [
            plat("ios_device", "iPhoneOS", "ios", true),
            plat("ios_simulator", "iPhoneSimulator", "ios", false),
            plat("macos", "MacOSX", "macos", true),
            plat("tvos_device", "AppleTVOS", "tvos", true),
            plat("tvos_simulator", "AppleTVSimulator", "tvos", false),
            plat("visionos_device", "XROS", "visionos", true),
            plat("visionos_simulator", "XRSimulator", "visionos", false),
            plat("watchos_device", "WatchOS", "watchos", true),
            plat("watchos_simulator", "WatchSimulator", "watchos", false),
            plat("catalyst", "MacOSX", "catalyst", true),
        ]
        .into_iter()
        .collect(),
    )))
}

#[cfg(test)]
mod unpack_tests {
    use super::*;

    const ENTRIES: &[(&str, &[u8])] = &[
        ("exports.bzl", b"exports"),
        ("a/b/c.bzl", b"deep file"),
        ("a/d.bzl", b"d"),
    ];

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zel-unpack-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_all(d: &Path) -> Result<(), String> {
        for (rel, bytes) in ENTRIES {
            let p = d.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).map_err(|e| e.to_string())?;
            std::fs::write(p, bytes).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    #[test]
    fn unpacks_when_missing_and_is_idempotent() {
        let root = scratch("missing");
        let dir = root.join("tree");
        ensure_unpacked(&dir, ENTRIES, &write_all).unwrap();
        assert!(is_complete(&dir, ENTRIES));
        ensure_unpacked(&dir, ENTRIES, &|_| Err("must not rewrite".into())).unwrap();
        // No staging leftovers.
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn rebuilds_a_folder_with_only_empty_subfolders() {
        // What macOS's temp cleaner leaves behind: the directory skeleton without any files.
        let root = scratch("skeleton");
        let dir = root.join("tree");
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        assert!(!is_complete(&dir, ENTRIES));
        ensure_unpacked(&dir, ENTRIES, &write_all).unwrap();
        assert!(is_complete(&dir, ENTRIES));
        assert_eq!(std::fs::read(dir.join("a/b/c.bzl")).unwrap(), b"deep file");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn rebuilds_a_folder_with_some_files_missing_or_truncated() {
        let root = scratch("partial");
        let dir = root.join("tree");
        write_all(&dir).unwrap();
        // The marker file survives, others are gone or damaged.
        std::fs::remove_file(dir.join("a/b/c.bzl")).unwrap();
        assert!(!is_complete(&dir, ENTRIES));
        ensure_unpacked(&dir, ENTRIES, &write_all).unwrap();
        assert!(is_complete(&dir, ENTRIES));

        std::fs::write(dir.join("a/d.bzl"), b"").unwrap();
        assert!(!is_complete(&dir, ENTRIES));
        ensure_unpacked(&dir, ENTRIES, &write_all).unwrap();
        assert_eq!(std::fs::read(dir.join("a/d.bzl")).unwrap(), b"d");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn replaces_files_and_dangling_symlinks_where_directories_belong() {
        let root = scratch("blocked-parent");
        let dir = root.join("tree");
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::write(dir.join("a/b"), b"not a directory").unwrap();
        std::fs::write(dir.join("exports.bzl"), b"exports").unwrap();
        ensure_unpacked(&dir, ENTRIES, &write_all).unwrap();
        assert!(is_complete(&dir, ENTRIES));
        #[cfg(unix)]
        {
            std::fs::remove_dir_all(dir.join("a/b")).unwrap();
            std::os::unix::fs::symlink(root.join("nowhere"), dir.join("a/b")).unwrap();
            assert!(!is_complete(&dir, ENTRIES));
            ensure_unpacked(&dir, ENTRIES, &write_all).unwrap();
            assert!(is_complete(&dir, ENTRIES));
        }
    }

    #[test]
    fn replaces_a_plain_file_in_the_way() {
        let root = scratch("file");
        let dir = root.join("tree");
        std::fs::write(&dir, b"junk").unwrap();
        ensure_unpacked(&dir, ENTRIES, &write_all).unwrap();
        assert!(is_complete(&dir, ENTRIES));
    }

    #[test]
    fn reports_the_real_cause_of_a_failure() {
        let root = scratch("fail");
        let dir = root.join("tree");
        let err = ensure_unpacked(&dir, ENTRIES, &|d| {
            Err(format!("{}: No space left on device", d.display()))
        })
        .unwrap_err();
        assert!(err.contains("No space left on device"), "{err}");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn concurrent_servers_converge_on_one_complete_tree() {
        let root = scratch("race");
        let dir = root.join("tree");
        std::fs::create_dir_all(dir.join("a")).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || ensure_unpacked(&dir, ENTRIES, &write_all))
            })
            .collect();
        for t in threads {
            t.join().unwrap().unwrap();
        }
        assert!(is_complete(&dir, ENTRIES));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn materialize_repairs_the_real_tree() {
        let root = scratch("real");
        let dir = PathBuf::from(materialize_in(&root).unwrap().to_string());
        assert!(dir.join("exports.bzl").is_file());
        // Simulate the temp cleaner: files vanish, the folders stay.
        for (rel, _) in zel_bazel_tools::builtins_files().iter().skip(1) {
            let _ = std::fs::remove_file(dir.join(rel));
        }
        let again = PathBuf::from(materialize_in(&root).unwrap().to_string());
        assert_eq!(dir, again);
        assert!(is_complete(&dir, zel_bazel_tools::builtins_files()));
    }
}
