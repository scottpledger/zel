//! Materializes `<binary>.runfiles` trees with `SymlinkTreeLayout` (Bazel's `SymlinkTreeHelper`) and `RunfilesTreeUpdater`
//! semantics: symlinks for every manifest entry, empty files for empty-valued entries, stale
//! entries removed (with chmod retry), directory-after-symlink pass, `MANIFEST` symlinked to
//! `<binary>.runfiles_manifest`, ISO-8859-1 manifest escaping, and `_repo_mapping`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
pub use zel_sandbox::{
    delete_tree, delete_trees_below, link_manifest, sync_symlink_tree, sync_symlink_tree_raw,
    RunfilesSymlinksMode, RunfilesTarget, RunfilesTreeData, RunfilesTreeUpdater,
};
use zel_vfs::PathFragment;

/// Options mirroring `--enable_runfiles` and `--legacy_external_runfiles`.
#[derive(Debug, Clone)]
pub struct RunfilesTreeOptions {
    pub enable_runfiles: bool,
    pub legacy_external_runfiles: bool,
    /// `(source_repo, apparent_name, canonical_name)` entries for `_repo_mapping`.
    pub repo_mapping: Vec<(String, String, String)>,
    /// Exec paths of unresolved symlink artifacts (`ctx.actions.declare_symlink` /
    /// `Artifact.is_unresolved_symlink`), whose raw `read_link` target must be replicated verbatim
    /// into the runfiles tree and manifest rather than absolutized to the execroot path.
    pub unresolved_symlink_paths: BTreeSet<String>,
}

impl Default for RunfilesTreeOptions {
    fn default() -> Self {
        Self {
            enable_runfiles: true,
            legacy_external_runfiles: false,
            repo_mapping: Vec::new(),
            unresolved_symlink_paths: BTreeSet::new(),
        }
    }
}

/// Port of `com.google.devtools.build.lib.exec.SymlinkTreeHelper`.
#[derive(Debug, Clone)]
pub struct SymlinkTreeLayout {
    pub input_manifest: PathBuf,
    pub output_manifest: PathBuf,
    pub symlink_tree_root: PathBuf,
    pub workspace_name: String,
}

impl SymlinkTreeLayout {
    pub fn new(
        input_manifest: PathBuf,
        output_manifest: PathBuf,
        symlink_tree_root: PathBuf,
        workspace_name: impl Into<String>,
    ) -> Self {
        Self {
            input_manifest,
            output_manifest,
            symlink_tree_root,
            workspace_name: workspace_name.into(),
        }
    }

    pub fn create_fileset_symlinks(
        &self,
        symlink_map: &BTreeMap<PathFragment, PathFragment>,
    ) -> io::Result<()> {
        let converted: BTreeMap<PathFragment, Option<PathFragment>> = symlink_map
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect();
        sync_symlink_tree(&self.symlink_tree_root, &converted)?;
        self.create_workspace_subdirectory()
    }

    pub fn create_runfiles_symlinks(
        &self,
        symlinks: &BTreeMap<PathFragment, Option<PathFragment>>,
    ) -> io::Result<()> {
        sync_symlink_tree(&self.symlink_tree_root, symlinks)?;
        self.create_workspace_subdirectory()
    }

    /// Like [`Self::create_runfiles_symlinks`], but preserves raw symlink target strings verbatim
    /// without collapsing `.` or `..` segments.
    pub fn create_runfiles_symlinks_raw(
        &self,
        symlinks: &BTreeMap<PathFragment, Option<String>>,
    ) -> io::Result<()> {
        sync_symlink_tree_raw(&self.symlink_tree_root, symlinks)?;
        self.create_workspace_subdirectory()
    }

    pub fn create_minimal_runfiles_directory(&self) -> io::Result<()> {
        delete_trees_below(&self.symlink_tree_root)?;
        self.link_manifest()?;
        self.create_workspace_subdirectory()
    }

    pub fn link_manifest(&self) -> io::Result<()> {
        link_manifest(&self.input_manifest, &self.output_manifest)
    }

    pub fn create_workspace_subdirectory(&self) -> io::Result<()> {
        std::fs::create_dir_all(self.symlink_tree_root.join(&self.workspace_name))
    }
}

fn escape_root_relative_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            ' ' => out.push_str("\\s"),
            '\n' => out.push_str("\\n"),
            '\\' => out.push_str("\\b"),
            c => out.push(c),
        }
    }
    out
}

fn escape_target_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\\' => out.push_str("\\b"),
            c => out.push(c),
        }
    }
    out
}

/// Formats `SOURCE_SYMLINKS` manifest text matching `SourceManifestAction.java`, including
/// space/newline/backslash escaping and ISO-8859-1 byte encoding.
pub fn encode_source_manifest_iso_8859_1(entries: &BTreeMap<String, String>) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in entries {
        let needs_escaping = k.contains(' ') || k.contains('\n') || v.contains('\n');
        let line = if needs_escaping {
            format!(
                " {} {}\n",
                escape_root_relative_path(k),
                escape_target_path(v)
            )
        } else {
            format!("{k} {v}\n")
        };
        for ch in line.chars() {
            let code = ch as u32;
            out.push(if code <= 0xFF { code as u8 } else { b'?' });
        }
    }
    out
}

/// Resolves runfiles manifest entries `(runfiles-relative path -> source exec path or "")`
/// using a caller-provided callback `read_unresolved_target(abs_path, is_declared_unresolved)`
/// that returns `Some(raw_symlink_target)` when the entry should preserve its raw symlink target
/// (declared unresolved symlinks or dangling symlinks) rather than absolutizing to `exec_root`.
pub fn resolve_manifest_entries_with<F>(
    exec_root: &Path,
    entries: &BTreeMap<String, String>,
    unresolved_symlink_paths: &BTreeSet<String>,
    workspace_name: &str,
    legacy_external_runfiles: bool,
    mut read_unresolved_target: F,
) -> BTreeMap<String, String>
where
    F: FnMut(&Path, bool) -> Option<String>,
{
    let mut all: BTreeMap<String, String> = entries.clone();
    // Legacy external runfiles: also expose external repos under `<workspace>/external/<repo>`.
    if legacy_external_runfiles && !workspace_name.is_empty() {
        for (k, v) in entries {
            if !k.starts_with(&format!("{workspace_name}/")) && !k.starts_with('_') {
                if let Some((repo, rest)) = k.split_once('/') {
                    all.entry(format!("{workspace_name}/external/{repo}/{rest}"))
                        .or_insert_with(|| v.clone());
                }
            }
        }
    }
    let exec_root_pf = PathFragment::create(&zel_vfs::strip_windows_nt_prefix(
        &exec_root.to_string_lossy(),
    ));
    all.into_iter()
        .map(|(k, v)| {
            let resolved = if v.is_empty() {
                String::new()
            } else {
                let v_pf = PathFragment::create(&zel_vfs::strip_windows_nt_prefix(&v));
                let is_abs =
                    Path::new(&v).is_absolute() || v.starts_with('/') || v_pf.is_absolute();
                let abs_path = if is_abs {
                    PathBuf::from(&v)
                } else {
                    exec_root.join(&v)
                };
                if let Some(raw_target) =
                    read_unresolved_target(&abs_path, unresolved_symlink_paths.contains(&v))
                {
                    zel_vfs::normalize_raw_symlink_target(&raw_target)
                } else if is_abs {
                    v_pf.path_string().to_string()
                } else {
                    exec_root_pf.get_relative(&v_pf).path_string().to_string()
                }
            };
            (k, resolved)
        })
        .collect()
}

/// Resolves runfiles manifest entries against the host filesystem at `exec_root`.
pub fn resolve_manifest_entries(
    exec_root: &Path,
    entries: &BTreeMap<String, String>,
    unresolved_symlink_paths: &BTreeSet<String>,
    workspace_name: &str,
    legacy_external_runfiles: bool,
) -> BTreeMap<String, String> {
    resolve_manifest_entries_with(
        exec_root,
        entries,
        unresolved_symlink_paths,
        workspace_name,
        legacy_external_runfiles,
        |abs_path, force_unresolved| {
            // Unresolved symlinks (`ctx.actions.declare_symlink` + `target_path`) replicate their
            // raw `read_link` target directly into the runfiles tree and manifest (matching Bazel's
            // `SymlinkTreeLayout` / `SourceManifestAction`), because relative targets like
            // `rules_python`'s venv `bin/python3 -> ../../../../../...` only resolve inside
            // `.runfiles`. Also replicate dangling symlinks when `unresolved_symlink_paths` was
            // not populated.
            let is_unresolved = force_unresolved
                || (std::fs::symlink_metadata(abs_path)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
                    && std::fs::metadata(abs_path).is_err());
            if is_unresolved {
                std::fs::read_link(abs_path)
                    .ok()
                    .map(|t| zel_vfs::normalize_raw_symlink_target(&t.to_string_lossy()))
            } else {
                None
            }
        },
    )
}

/// Writes `bytes` to `path`, replacing it if it is read-only: outputs of earlier steps are made
/// read-only (`0555`), and Bazel deletes an output before its action rewrites it.
fn write_replacing(path: &Path, bytes: &[u8]) -> io::Result<()> {
    match std::fs::write(path, bytes) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            // Either the file is read-only or its directory is: make the directory writable
            // (a no-op if it is), delete the file (it may not exist) and write it anew.
            #[cfg(unix)]
            if let Some(parent) = path.parent() {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(parent)?.permissions().mode();
                if mode & 0o700 != 0o700 {
                    std::fs::set_permissions(
                        parent,
                        std::fs::Permissions::from_mode(mode | 0o700),
                    )?;
                }
            }
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            std::fs::write(path, bytes)
        }
        other => other,
    }
}

/// Builds the runfiles tree. `entries` maps runfiles-relative paths to execroot-relative (or
/// absolute) source paths; an empty value creates an empty file. Returns the manifest text written.
pub fn build_runfiles_tree(
    exec_root: &Path,
    executable: &Path,
    workspace_name: &str,
    entries: &BTreeMap<String, String>,
    opts: &RunfilesTreeOptions,
) -> io::Result<String> {
    let mut dir = executable.as_os_str().to_owned();
    dir.push(".runfiles");
    let dir = PathBuf::from(dir);
    let mut manifest_path = executable.as_os_str().to_owned();
    manifest_path.push(".runfiles_manifest");
    let input_manifest = PathBuf::from(&manifest_path);

    let resolved_entries = resolve_manifest_entries(
        exec_root,
        entries,
        &opts.unresolved_symlink_paths,
        workspace_name,
        opts.legacy_external_runfiles,
    );
    let manifest_bytes = encode_source_manifest_iso_8859_1(&resolved_entries);
    let manifest = String::from_utf8_lossy(&manifest_bytes).into_owned();

    let needs_write = match std::fs::read(&input_manifest) {
        Ok(existing) => existing != manifest_bytes,
        Err(_) => true,
    };
    if needs_write {
        if let Some(p) = input_manifest.parent() {
            std::fs::create_dir_all(p)?;
        }
        write_replacing(&input_manifest, &manifest_bytes)?;
    }
    let out_manifest = dir.join("MANIFEST");
    let helper = SymlinkTreeLayout::new(input_manifest, out_manifest, dir.clone(), workspace_name);
    if !opts.enable_runfiles {
        // Minimal runfiles directory (`SymlinkTreeHelper.createMinimalRunfilesDirectory`):
        // keep the `.runfiles` root, delete trees below it, symlink `MANIFEST` -> input_manifest,
        // and create the workspace subdirectory.
        helper.create_minimal_runfiles_directory()?;
        return Ok(manifest);
    }

    let mut symlink_map: BTreeMap<PathFragment, Option<String>> = BTreeMap::new();
    for (k, v) in &resolved_entries {
        if k == "MANIFEST" {
            continue;
        }
        let target = if v.is_empty() { None } else { Some(v.clone()) };
        symlink_map.insert(PathFragment::create(k), target);
    }

    helper.create_runfiles_symlinks_raw(&symlink_map)?;
    helper.link_manifest()?;
    if !symlink_map.contains_key(&PathFragment::create("_repo_mapping"))
        && !opts.repo_mapping.is_empty()
    {
        let mut rm = String::new();
        for (src, app, canon) in &opts.repo_mapping {
            let _ = writeln!(rm, "{src},{app},{canon}");
        }
        std::fs::write(dir.join("_repo_mapping"), rm)?;
    }
    Ok(manifest)
}

/// Entry kind passed to [`compute_runfiles_artifact_map`] (`SymlinkTreeStrategy.java`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunfilesEntryKind {
    /// Regular artifact or unresolved symlink target.
    Artifact(PathFragment),
    /// Nested `.runfiles` tree artifact (`Artifact.isRunfilesTree()`): dropped by `SymlinkTreeStrategy`.
    NestedRunfilesTree(PathFragment),
    /// Empty placeholder file (`empty_filenames`).
    EmptyFile,
}

/// Computes the filtered runfiles symlink map per `SymlinkTreeStrategy.computeRunfilesArtifactMap`:
/// - rejects empty and absolute runfiles keys,
/// - drops nested `.runfiles` tree artifacts,
/// - drops entries obscured by a non-null ancestor directory/symlink entry,
/// - lets `empty_filenames` overwrite an existing entry,
/// - adds `<workspace_name>/.runfile -> None` when no `<workspace_name>/...` entry was seen,
/// - includes `_repo_mapping` only when `repo_mapping_manifest` is `Some`.
pub fn compute_runfiles_artifact_map(
    workspace_name: &str,
    entries: &[(PathFragment, RunfilesEntryKind)],
    empty_filenames: &[PathFragment],
    repo_mapping_manifest: Option<&PathFragment>,
) -> io::Result<BTreeMap<PathFragment, Option<PathFragment>>> {
    let mut non_empty: BTreeMap<PathFragment, PathFragment> = BTreeMap::new();
    for (key, kind) in entries {
        if key.is_empty() || key.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Invalid runfiles path: '{key}'"),
            ));
        }
        match kind {
            RunfilesEntryKind::NestedRunfilesTree(_) => continue,
            RunfilesEntryKind::Artifact(target) => {
                non_empty.insert(key.clone(), target.clone());
            }
            RunfilesEntryKind::EmptyFile => {}
        }
    }

    // Drop entries obscured by a strict non-null ancestor (`a` obscures `a/b`).
    let mut map: BTreeMap<PathFragment, Option<PathFragment>> = BTreeMap::new();
    for (key, target) in &non_empty {
        let mut obscured = false;
        let mut cur = key.parent_directory();
        while let Some(anc) = cur {
            if anc.is_empty() {
                break;
            }
            if non_empty.contains_key(&anc) {
                obscured = true;
                break;
            }
            cur = anc.parent_directory();
        }
        if !obscured {
            map.insert(key.clone(), Some(target.clone()));
        }
    }

    for (_, kind) in entries {
        if matches!(kind, RunfilesEntryKind::EmptyFile) {
            // Handled below alongside `empty_filenames` in entry order.
        }
    }
    for (key, kind) in entries {
        if matches!(kind, RunfilesEntryKind::EmptyFile) {
            map.insert(key.clone(), None);
        }
    }
    for empty in empty_filenames {
        if empty.is_empty() || empty.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Invalid empty runfiles path: '{empty}'"),
            ));
        }
        let ws_prefixed = PathFragment::create(workspace_name).get_relative(empty);
        map.insert(ws_prefixed, None);
    }

    let ws_prefix = format!("{workspace_name}/");
    let has_ws_entry = map
        .keys()
        .any(|k| k.path_string() == workspace_name || k.path_string().starts_with(&ws_prefix));
    if !has_ws_entry && !workspace_name.is_empty() {
        map.insert(
            PathFragment::create(&format!("{workspace_name}/.runfile")),
            None,
        );
    }

    if let Some(rm) = repo_mapping_manifest {
        map.insert(PathFragment::create("_repo_mapping"), Some(rm.clone()));
    }

    Ok(map)
}

/// The tree paths (as [`build_runfiles_tree`] makes them, `--legacy_external_runfiles` aliases
/// included) whose source is one of `unresolved_symlink_paths`, with that source: those stay
/// symlinks as spawn inputs, read from the source artifact.
pub fn unresolved_symlink_tree_sources(
    entries: &BTreeMap<String, String>,
    unresolved_symlink_paths: &BTreeSet<String>,
    workspace_name: &str,
    legacy_external_runfiles: bool,
) -> BTreeMap<String, String> {
    let mut keys = BTreeMap::new();
    for (k, v) in entries {
        if !unresolved_symlink_paths.contains(v) {
            continue;
        }
        keys.insert(k.clone(), v.clone());
        if legacy_external_runfiles
            && !workspace_name.is_empty()
            && !k.starts_with(&format!("{workspace_name}/"))
            && !k.starts_with('_')
        {
            if let Some((repo, rest)) = k.split_once('/') {
                // `resolve_manifest_entries_with` keeps an existing entry over the alias.
                let alias = format!("{workspace_name}/external/{repo}/{rest}");
                if !entries.contains_key(&alias) {
                    keys.insert(alias, v.clone());
                }
            }
        }
    }
    keys
}

/// The tree paths of [`unresolved_symlink_tree_sources`].
pub fn unresolved_symlink_tree_keys(
    entries: &BTreeMap<String, String>,
    unresolved_symlink_paths: &BTreeSet<String>,
    workspace_name: &str,
    legacy_external_runfiles: bool,
) -> BTreeSet<String> {
    unresolved_symlink_tree_sources(
        entries,
        unresolved_symlink_paths,
        workspace_name,
        legacy_external_runfiles,
    )
    .into_keys()
    .collect()
}

/// The spawn inputs of an action that runs `tool_exe`, with the tool's runfiles expressed the way
/// Bazel does (`FilesToRunProvider` + `SpawnInputExpander.addRunfilesToInputs`): the executable
/// and the `<exe>.runfiles/<path>` tree entries (including `_repo_mapping` and the empty
/// `<workspace>/.runfile` placeholder) are inputs, while the `<exe>.runfiles_manifest` and
/// `<exe>.repo_mapping` files and the runfiles sources that only get there through the tree are not.
/// The manifest lists absolute execroot paths, so keeping it as an input made the action key depend
/// on the output base.
///
/// `tool_paths` are the exec paths of the action's tools (a runfiles source must be one to be
/// dropped, so a file the action also names as an ordinary input stays one) and `tool_exes` those of
/// them that are executables with their own runfiles (kept, since their own tree does not list
/// them). `tree_keys` are the runfiles-relative paths of the tree [`build_runfiles_tree`] built.
pub fn spawn_inputs_with_runfiles_tree(
    inputs: Vec<PathFragment>,
    tool_exe: &str,
    tool_paths: &BTreeSet<String>,
    tool_exes: &BTreeSet<String>,
    entries: &BTreeMap<String, String>,
    tree_keys: &BTreeSet<String>,
) -> Vec<PathFragment> {
    let mut drop: BTreeSet<&str> = BTreeSet::new();
    let manifest = format!("{tool_exe}.runfiles_manifest");
    let repo_mapping = format!("{tool_exe}.repo_mapping");
    drop.insert(&manifest);
    drop.insert(&repo_mapping);
    for target in entries.values() {
        if !target.is_empty() && !tool_exes.contains(target) && tool_paths.contains(target) {
            drop.insert(target);
        }
    }
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out: Vec<PathFragment> = Vec::with_capacity(inputs.len() + tree_keys.len());
    for p in inputs {
        if drop.contains(p.path_string()) {
            continue;
        }
        if seen.insert(p.path_string().to_string()) {
            out.push(p);
        }
    }
    for key in tree_keys {
        if key == "MANIFEST" {
            continue;
        }
        let path = format!("{tool_exe}.runfiles/{key}");
        if seen.insert(path.clone()) {
            out.push(PathFragment::create(&path));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn rebuilding_replaces_a_read_only_manifest_and_works_in_a_read_only_directory() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("zel-rf-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("pkg/data.txt"), "d").unwrap();
        let bin = root.join("bazel-out/k8-opt-exec/bin/pkg");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("t");
        std::fs::write(&exe, "x").unwrap();
        // What a tool's outputs look like: files and directories made read-only, with a
        // manifest from an earlier step that differs from the resolved one.
        let manifest = bin.join("t.runfiles_manifest");
        std::fs::write(&manifest, "stale\n").unwrap();
        std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o555)).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o555)).unwrap();
        let mut entries = BTreeMap::new();
        entries.insert("_main/pkg/data.txt".to_string(), "pkg/data.txt".to_string());
        let opts = RunfilesTreeOptions {
            enable_runfiles: true,
            legacy_external_runfiles: false,
            repo_mapping: Vec::new(),
            unresolved_symlink_paths: Default::default(),
        };
        let r = build_runfiles_tree(&root, &exe, "_main", &entries, &opts);
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        r.unwrap();
        assert!(bin.join("t.runfiles/_main/pkg/data.txt").exists());
        // No manifest at all, in a read-only directory.
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(bin.join("t.runfiles")).unwrap();
        std::fs::remove_file(&manifest).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = build_runfiles_tree(&root, &exe, "_main", &entries, &opts);
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        r.unwrap();
        assert!(manifest.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn builds_tree_prunes_stale_and_writes_manifest() {
        let root = std::env::temp_dir().join(format!("zel-rf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("pkg/data.txt"), "d").unwrap();
        let exe = root.join("bazel-out/k8-fastbuild/bin/pkg/t");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let mut entries = BTreeMap::new();
        entries.insert("_main/pkg/data.txt".to_string(), "pkg/data.txt".to_string());
        entries.insert("_main/pkg/__init__.py".to_string(), String::new());
        entries.insert("ext+/lib/x.txt".to_string(), "pkg/data.txt".to_string());
        let m = build_runfiles_tree(
            &root,
            &exe,
            "_main",
            &entries,
            &RunfilesTreeOptions::default(),
        )
        .unwrap();
        let rf = PathBuf::from(format!("{}.runfiles", exe.display()));
        assert_eq!(
            std::fs::read_to_string(rf.join("_main/pkg/data.txt")).unwrap(),
            "d"
        );
        #[cfg(unix)]
        assert!(std::fs::symlink_metadata(rf.join("_main/pkg/data.txt"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read(rf.join("_main/pkg/__init__.py")).unwrap(),
            b""
        );
        assert!(!rf.join("_repo_mapping").exists());
        assert_eq!(std::fs::read_to_string(rf.join("MANIFEST")).unwrap(), m);
        // Output MANIFEST is a symlink to `<exe>.runfiles_manifest`.
        #[cfg(unix)]
        {
            assert!(std::fs::symlink_metadata(rf.join("MANIFEST"))
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(
                std::fs::read_link(rf.join("MANIFEST")).unwrap(),
                PathBuf::from(format!("{}.runfiles_manifest", exe.display()))
            );
        }
        assert!(m.contains(&format!(
            "_main/pkg/data.txt {}",
            PathFragment::create(&root.join("pkg/data.txt").to_string_lossy())
        )));
        assert!(std::path::Path::new(&format!("{}.runfiles_manifest", exe.display())).exists());
        // Stale entry removed on rebuild, and MANIFEST remains a symlink even when input_manifest exists.
        std::fs::write(rf.join("_main/stale"), "x").unwrap();
        entries.remove("ext+/lib/x.txt");
        build_runfiles_tree(
            &root,
            &exe,
            "_main",
            &entries,
            &RunfilesTreeOptions::default(),
        )
        .unwrap();
        assert!(!rf.join("_main/stale").exists());
        assert!(!rf.join("ext+/lib/x.txt").exists());
        #[cfg(unix)]
        assert!(std::fs::symlink_metadata(rf.join("MANIFEST"))
            .unwrap()
            .file_type()
            .is_symlink());
        // Manifest-only mode creates minimal runfiles directory (workspace subdir + MANIFEST symlink).
        let o = RunfilesTreeOptions {
            enable_runfiles: false,
            ..Default::default()
        };
        build_runfiles_tree(&root, &exe, "_main", &entries, &o).unwrap();
        assert!(rf.exists());
        assert!(rf.join("_main").is_dir());
        assert!(rf.join("MANIFEST").exists());
        assert!(!rf.join("_main/pkg/data.txt").exists());
    }

    #[test]
    fn manifest_escaping_and_symlink_tree_helper_repairs() {
        let mut entries = BTreeMap::new();
        entries.insert("a b\\c".into(), "/src/x y".into());
        entries.insert("nl".into(), "/src/line\nbreak".into());
        let encoded = encode_source_manifest_iso_8859_1(&entries);
        let text = String::from_utf8(encoded).unwrap();
        assert!(text.contains(" a\\sb\\bc /src/x y\n"), "{text:?}");
        assert!(text.contains(" nl /src/line\\nbreak\n"), "{text:?}");

        let root = std::env::temp_dir().join(format!("zel-sth-{}", std::process::id()));
        let _ = delete_tree(&root);
        let rf = root.join("rf");
        std::fs::create_dir_all(&rf).unwrap();
        let helper = SymlinkTreeLayout::new(
            root.join("rf_manifest"),
            rf.join("MANIFEST"),
            rf.clone(),
            "_main",
        );

        // Rejects empty and absolute keys.
        let mut bad = BTreeMap::new();
        bad.insert(PathFragment::create("/abs"), None);
        assert!(helper.create_runfiles_symlinks(&bad).is_err());

        // Directory replaces symlink when both are present at the same prefix, and existing
        // regular file for empty placeholder is left untruncated.
        std::fs::write(rf.join("keep_empty"), b"existing-bytes").unwrap();
        std::fs::create_dir_all(rf.join("was_dir")).unwrap();
        std::fs::write(rf.join("was_dir/inner"), b"1").unwrap();
        let mut map = BTreeMap::new();
        map.insert(PathFragment::create("keep_empty"), None);
        map.insert(
            PathFragment::create("was_dir"),
            Some(PathFragment::create("/t")),
        );
        map.insert(
            PathFragment::create("pref"),
            Some(PathFragment::create("/link_target")),
        );
        map.insert(
            PathFragment::create("pref/sub"),
            Some(PathFragment::create("/sub_target")),
        );
        helper.create_runfiles_symlinks(&map).unwrap();
        assert_eq!(
            std::fs::read(rf.join("keep_empty")).unwrap(),
            b"existing-bytes"
        );
        #[cfg(unix)]
        {
            assert!(std::fs::symlink_metadata(rf.join("was_dir"))
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(std::fs::symlink_metadata(rf.join("pref/sub"))
                .unwrap()
                .file_type()
                .is_symlink());
        }
        assert!(std::fs::symlink_metadata(rf.join("pref")).unwrap().is_dir());
    }

    #[test]
    fn runfiles_tree_updater_deduplicates_permanently_and_honors_build_runfile_links() {
        let root = std::env::temp_dir().join(format!("zel-rtu-{}", std::process::id()));
        let _ = delete_tree(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("src.txt"), "hi").unwrap();

        let updater = RunfilesTreeUpdater::new();
        let mut mapping = BTreeMap::new();
        mapping.insert(
            PathFragment::create("_main/src.txt"),
            Some(RunfilesTarget::File {
                exec_path: PathFragment::create("src.txt"),
                is_symlink: false,
            }),
        );

        // build_runfile_links = true returns immediately without creating anything.
        let skip_tree = RunfilesTreeData {
            exec_path: PathFragment::create("skip.runfiles"),
            workspace_name: "_main".into(),
            mapping: mapping.clone(),
            build_runfile_links: true,
            symlinks_mode: RunfilesSymlinksMode::Create,
        };
        updater.update_runfiles(&root, &[skip_tree]).unwrap();
        assert!(!root.join("skip.runfiles").exists());

        // Missing input manifest is a permanent no-op for the updater.
        let missing_manifest_tree = RunfilesTreeData {
            exec_path: PathFragment::create("t.runfiles"),
            workspace_name: "_main".into(),
            mapping: mapping.clone(),
            build_runfile_links: false,
            symlinks_mode: RunfilesSymlinksMode::Create,
        };
        updater
            .update_runfiles(&root, std::slice::from_ref(&missing_manifest_tree))
            .unwrap();
        assert!(!root.join("t.runfiles/MANIFEST").exists());
        // Even if input manifest is created later, the same updater does not retry.
        std::fs::write(root.join("t.runfiles_manifest"), "_main/src.txt src.txt\n").unwrap();
        updater
            .update_runfiles(&root, &[missing_manifest_tree])
            .unwrap();
        assert!(!root.join("t.runfiles/MANIFEST").exists());

        // A fresh updater materializes the tree and symlinks MANIFEST -> t.runfiles_manifest.
        let updater2 = RunfilesTreeUpdater::new();
        let tree2 = RunfilesTreeData {
            exec_path: PathFragment::create("t.runfiles"),
            workspace_name: "_main".into(),
            mapping,
            build_runfile_links: false,
            symlinks_mode: RunfilesSymlinksMode::Create,
        };
        updater2.update_runfiles(&root, &[tree2]).unwrap();
        #[cfg(unix)]
        assert!(std::fs::symlink_metadata(root.join("t.runfiles/MANIFEST"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_to_string(root.join("t.runfiles/_main/src.txt")).unwrap(),
            "hi"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unresolved_relative_symlinks_preserved_in_runfiles_tree_and_manifest() {
        let root = std::env::temp_dir().join(format!("zel-rf-unres-{}", std::process::id()));
        let _ = delete_tree(&root);
        let exec_root = root.join("execroot/_main");
        std::fs::create_dir_all(exec_root.join("external/ext_py/bin")).unwrap();
        std::fs::write(
            exec_root.join("external/ext_py/bin/python3"),
            "#!/bin/sh\necho VENV_OK\n",
        )
        .unwrap();
        std::fs::create_dir_all(exec_root.join("pkg")).unwrap();
        std::fs::write(exec_root.join("pkg/real.txt"), "real").unwrap();
        // Normal source symlink (resolves on disk, NOT an unresolved symlink artifact).
        std::os::unix::fs::symlink("real.txt", exec_root.join("pkg/src_sym.txt")).unwrap();

        // Derived unresolved relative symlink whose target is dangling in `bazel-out` and only
        // resolves when placed inside `bundler.runfiles/rules_pylyglot+/pylyglot/private/_bundler.venv/bin/`.
        let venv_bin = exec_root.join(
            "bazel-out/k8-opt-exec/bin/external/rules_pylyglot+/pylyglot/private/_bundler.venv/bin",
        );
        std::fs::create_dir_all(&venv_bin).unwrap();
        let rel_target = "../../../../../ext_py/bin/python3";
        std::os::unix::fs::symlink(rel_target, venv_bin.join("python3")).unwrap();
        assert!(
            std::fs::metadata(venv_bin.join("python3")).is_err(),
            "symlink should be dangling from bazel-out"
        );

        // Unresolved relative symlink whose target also happens to resolve locally in bazel-out.
        let out_pkg = exec_root.join("bazel-out/k8-opt-exec/bin/pkg");
        std::fs::create_dir_all(out_pkg.join("sub")).unwrap();
        std::fs::write(out_pkg.join("sibling.txt"), "local-sib").unwrap();
        std::os::unix::fs::symlink("../sibling.txt", out_pkg.join("sub/unres_existing")).unwrap();

        // Unresolved absolute symlink.
        std::os::unix::fs::symlink("/etc/hosts", out_pkg.join("sub/unres_abs")).unwrap();

        let exe = exec_root
            .join("bazel-out/k8-opt-exec/bin/external/rules_pylyglot+/pylyglot/private/bundler");
        let mut entries = BTreeMap::new();
        let venv_exec = "bazel-out/k8-opt-exec/bin/external/rules_pylyglot+/pylyglot/private/_bundler.venv/bin/python3";
        entries.insert(
            "rules_pylyglot+/pylyglot/private/_bundler.venv/bin/python3".to_string(),
            venv_exec.to_string(),
        );
        entries.insert(
            "ext_py/bin/python3".to_string(),
            "external/ext_py/bin/python3".to_string(),
        );
        entries.insert("_main/pkg/real.txt".to_string(), "pkg/real.txt".to_string());
        entries.insert(
            "_main/pkg/src_sym.txt".to_string(),
            "pkg/src_sym.txt".to_string(),
        );
        entries.insert(
            "_main/pkg/sibling.txt".to_string(),
            "bazel-out/k8-opt-exec/bin/pkg/sibling.txt".to_string(),
        );
        entries.insert(
            "_main/pkg/sub/unres_existing".to_string(),
            "bazel-out/k8-opt-exec/bin/pkg/sub/unres_existing".to_string(),
        );
        entries.insert(
            "_main/pkg/sub/unres_abs".to_string(),
            "bazel-out/k8-opt-exec/bin/pkg/sub/unres_abs".to_string(),
        );

        let mut opts = RunfilesTreeOptions::default();
        opts.unresolved_symlink_paths.insert(venv_exec.to_string());
        opts.unresolved_symlink_paths
            .insert("bazel-out/k8-opt-exec/bin/pkg/sub/unres_existing".to_string());
        opts.unresolved_symlink_paths
            .insert("bazel-out/k8-opt-exec/bin/pkg/sub/unres_abs".to_string());

        let manifest = build_runfiles_tree(&exec_root, &exe, "_main", &entries, &opts).unwrap();
        let rf = PathBuf::from(format!("{}.runfiles", exe.display()));

        // 1. Dangling relative symlink is replicated verbatim and now resolves inside `.runfiles`.
        let rf_py = rf.join("rules_pylyglot+/pylyglot/private/_bundler.venv/bin/python3");
        assert_eq!(
            std::fs::read_link(&rf_py).unwrap(),
            PathBuf::from(rel_target)
        );
        assert_eq!(
            std::fs::read_to_string(&rf_py).unwrap(),
            "#!/bin/sh\necho VENV_OK\n"
        );
        assert!(manifest.contains(&format!(
            "rules_pylyglot+/pylyglot/private/_bundler.venv/bin/python3 {rel_target}\n"
        )));

        // 2. Non-dangling source symlink points to its execroot path (not read_link'd).
        assert_eq!(
            std::fs::read_link(rf.join("_main/pkg/src_sym.txt")).unwrap(),
            exec_root.join("pkg/src_sym.txt")
        );

        // 3. Declared unresolved symlinks (existing relative & absolute) replicate raw targets.
        assert_eq!(
            std::fs::read_link(rf.join("_main/pkg/sub/unres_existing")).unwrap(),
            PathBuf::from("../sibling.txt")
        );
        assert_eq!(
            std::fs::read_link(rf.join("_main/pkg/sub/unres_abs")).unwrap(),
            PathBuf::from("/etc/hosts")
        );

        // 4. Even without `unresolved_symlink_paths`, a dangling relative symlink is still preserved.
        let exe2 = exec_root
            .join("bazel-out/k8-opt-exec/bin/external/rules_pylyglot+/pylyglot/private/bundler2");
        build_runfiles_tree(
            &exec_root,
            &exe2,
            "_main",
            &entries,
            &RunfilesTreeOptions::default(),
        )
        .unwrap();
        let rf2_py = PathBuf::from(format!("{}.runfiles", exe2.display()))
            .join("rules_pylyglot+/pylyglot/private/_bundler.venv/bin/python3");
        assert_eq!(
            std::fs::read_link(&rf2_py).unwrap(),
            PathBuf::from(rel_target)
        );
        assert_eq!(
            std::fs::read_to_string(&rf2_py).unwrap(),
            "#!/bin/sh\necho VENV_OK\n"
        );

        // 5. Existing `.runfiles_manifest` containing stale `bazel-out` paths is rewritten with
        //    the resolved raw targets for both `enable_runfiles: true` and `enable_runfiles: false`.
        let exe3 = exec_root
            .join("bazel-out/k8-opt-exec/bin/external/rules_pylyglot+/pylyglot/private/bundler3");
        let stale_manifest_path = PathBuf::from(format!("{}.runfiles_manifest", exe3.display()));
        std::fs::write(
            &stale_manifest_path,
            format!("rules_pylyglot+/pylyglot/private/_bundler.venv/bin/python3 {venv_exec}\n"),
        )
        .unwrap();
        build_runfiles_tree(
            &exec_root,
            &exe3,
            "_main",
            &entries,
            &RunfilesTreeOptions {
                enable_runfiles: false,
                unresolved_symlink_paths: opts.unresolved_symlink_paths.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        let on_disk_mf = std::fs::read_to_string(&stale_manifest_path).unwrap();
        let in_tree_mf = std::fs::read_to_string(PathBuf::from(format!(
            "{}.runfiles/MANIFEST",
            exe3.display()
        )))
        .unwrap();
        assert_eq!(on_disk_mf, in_tree_mf);
        assert!(
            on_disk_mf.contains(&format!(
                "rules_pylyglot+/pylyglot/private/_bundler.venv/bin/python3 {rel_target}\n"
            )),
            "expected raw symlink target in manifest:\n{on_disk_mf}"
        );
        assert!(
            !on_disk_mf.contains(venv_exec),
            "stale bazel-out path should not remain in manifest:\n{on_disk_mf}"
        );

        let _ = delete_tree(&root);
    }
    #[test]
    fn spawn_inputs_use_the_runfiles_tree_instead_of_the_manifest_files() {
        let pf = |s: &str| PathFragment::create(s);
        let tool_paths: BTreeSet<String> = [
            "bin/t",
            "bin/t.runfiles_manifest",
            "bin/t.repo_mapping",
            "lib/data.txt",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        let entries: BTreeMap<String, String> = [
            ("_main/data.txt", "lib/data.txt"),
            ("_main/bin/t", "bin/t"),
            ("_repo_mapping", "bin/t.repo_mapping"),
            ("_main/.runfile", ""),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let keys: BTreeSet<String> = entries
            .keys()
            .cloned()
            .chain(["MANIFEST".to_string()])
            .collect();
        let inputs = vec![
            pf("bin/t"),
            pf("bin/t.runfiles_manifest"),
            pf("bin/t.repo_mapping"),
            pf("lib/data.txt"),
            pf("src/in.txt"),
        ];
        let out = spawn_inputs_with_runfiles_tree(
            inputs,
            "bin/t",
            &tool_paths,
            &["bin/t".to_string()].into_iter().collect(),
            &entries,
            &keys,
        );
        let got: Vec<&str> = out.iter().map(PathFragment::path_string).collect();
        assert_eq!(
            got,
            vec![
                "bin/t",
                "src/in.txt",
                "bin/t.runfiles/_main/.runfile",
                "bin/t.runfiles/_main/bin/t",
                "bin/t.runfiles/_main/data.txt",
                "bin/t.runfiles/_repo_mapping",
            ]
        );
        // A runfiles source that is not a tool of the action stays an ordinary input.
        let only_exe: BTreeSet<String> = ["bin/t".to_string()].into_iter().collect();
        let out = spawn_inputs_with_runfiles_tree(
            vec![pf("bin/t"), pf("lib/data.txt")],
            "bin/t",
            &only_exe,
            &only_exe,
            &entries,
            &BTreeSet::new(),
        );
        assert_eq!(out.len(), 2);
    }
    #[test]
    fn another_tools_executable_in_the_runfiles_stays_an_input() {
        let tool_paths: BTreeSet<String> = ["a", "b"].iter().map(ToString::to_string).collect();
        let tool_exes = tool_paths.clone();
        let entries: BTreeMap<String, String> = [("_main/b".to_string(), "b".to_string())]
            .into_iter()
            .collect();
        let keys: BTreeSet<String> = entries.keys().cloned().collect();
        let out = spawn_inputs_with_runfiles_tree(
            vec![PathFragment::create("a"), PathFragment::create("b")],
            "a",
            &tool_paths,
            &tool_exes,
            &entries,
            &keys,
        );
        let got: Vec<&str> = out.iter().map(PathFragment::path_string).collect();
        assert_eq!(got, vec!["a", "b", "a.runfiles/_main/b"]);
    }

    #[test]
    fn unresolved_symlink_sources_are_found_by_tree_key_including_legacy_aliases() {
        let entries: BTreeMap<String, String> =
            [("repo/link", "out/link"), ("_main/file", "src/file")]
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        let unresolved: BTreeSet<String> = ["out/link".to_string()].into_iter().collect();
        let keys = unresolved_symlink_tree_keys(&entries, &unresolved, "_main", true);
        let got: Vec<&str> = keys.iter().map(String::as_str).collect();
        assert_eq!(got, vec!["_main/external/repo/link", "repo/link"]);
        let keys = unresolved_symlink_tree_keys(&entries, &unresolved, "_main", false);
        assert_eq!(keys.len(), 1);
        // An existing entry at the alias path wins over the alias, so it is not a symlink input.
        let mut with_alias = entries;
        with_alias.insert(
            "_main/external/repo/link".to_string(),
            "src/real".to_string(),
        );
        let keys = unresolved_symlink_tree_keys(&with_alias, &unresolved, "_main", true);
        let got: Vec<&str> = keys.iter().map(String::as_str).collect();
        assert_eq!(got, vec!["repo/link"]);
    }
}

/// What a tool's `.runfiles` tree looked like when this process last built it completely: the
/// spec it was built from and the manifest file it was built beside. A later action that finds
/// the same spec, the same manifest file (size and modification time, so a rewritten manifest
/// counts as changed) and the tree's `MANIFEST` in place can skip the exclusive rebuild that
/// stalls every sandbox being prepared (Bazel's `RunfilesTreeUpdater` updates a tree once per
/// command).
#[derive(Clone, PartialEq, Eq)]
struct BuiltTree {
    spec_hash: u64,
    manifest_len: u64,
    manifest_mtime: Option<std::time::SystemTime>,
}

static BUILT_TREES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, BuiltTree>>,
> = std::sync::LazyLock::new(Default::default);

fn current_stamp(executable: &Path, spec_hash: u64) -> Option<BuiltTree> {
    let mut manifest = executable.as_os_str().to_owned();
    manifest.push(".runfiles_manifest");
    let md = std::fs::metadata(&manifest).ok()?;
    let mut tree_manifest = executable.as_os_str().to_owned();
    tree_manifest.push(".runfiles/MANIFEST");
    std::fs::symlink_metadata(&tree_manifest).ok()?;
    Some(BuiltTree {
        spec_hash,
        manifest_len: md.len(),
        manifest_mtime: md.modified().ok(),
    })
}

/// A hash of everything that decides what a tool's runfiles tree contains.
pub fn spec_hash(
    workspace_name: &str,
    entries: &BTreeMap<String, String>,
    opts: &RunfilesTreeOptions,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    workspace_name.hash(&mut h);
    entries.hash(&mut h);
    opts.enable_runfiles.hash(&mut h);
    opts.legacy_external_runfiles.hash(&mut h);
    opts.repo_mapping.hash(&mut h);
    opts.unresolved_symlink_paths.hash(&mut h);
    h.finish()
}

/// Forgets what was remembered about the tree of `executable` (its rebuild failed, so it may be
/// half updated).
pub fn forget_built_tree(executable: &Path) {
    BUILT_TREES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(executable);
}

/// Whether the tree of `executable` was built completely from this very spec and is still there.
pub fn tree_built_from(executable: &Path, spec_hash: u64) -> bool {
    let built = BUILT_TREES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(executable)
        .cloned();
    built.is_some_and(|b| Some(b) == current_stamp(executable, spec_hash))
}

/// Remembers that the tree of `executable` was just built from the spec with `spec_hash`, if every
/// source it links to exists (a tree built before its generated sources exist is rebuilt by the
/// next action instead of being trusted).
pub fn remember_built_tree(
    exec_root: &Path,
    executable: &Path,
    spec_hash: u64,
    entries: &BTreeMap<String, String>,
    unresolved_symlink_paths: &std::collections::BTreeSet<String>,
) {
    // A tree that links to an unresolved symlink bakes in that symlink's target as read now, so
    // a later change of the source would go unseen: such trees are always rebuilt.
    let complete = entries.values().all(|src| {
        src.is_empty()
            || (!unresolved_symlink_paths.contains(src)
                && std::fs::symlink_metadata(exec_root.join(src)).is_ok())
    });
    if !complete {
        BUILT_TREES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(executable);
        return;
    }
    if let Some(stamp) = current_stamp(executable, spec_hash) {
        BUILT_TREES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(executable.to_path_buf(), stamp);
    }
}

#[cfg(test)]
mod built_tree_tests {
    use super::*;

    #[test]
    fn a_tree_is_trusted_only_while_spec_manifest_and_tree_are_unchanged() {
        let d = std::env::temp_dir().join(format!("zel-built-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("pkg")).unwrap();
        std::fs::write(d.join("pkg/data.txt"), b"x").unwrap();
        let exe = d.join("pkg/tool");
        std::fs::write(&exe, b"#!/bin/sh\n").unwrap();
        let mut entries = BTreeMap::new();
        entries.insert("_main/pkg/data.txt".to_string(), "pkg/data.txt".to_string());
        let opts = RunfilesTreeOptions {
            enable_runfiles: true,
            legacy_external_runfiles: false,
            repo_mapping: Vec::new(),
            unresolved_symlink_paths: Default::default(),
        };
        let h = spec_hash("_main", &entries, &opts);
        assert!(!tree_built_from(&exe, h), "nothing built yet");
        build_runfiles_tree(&d, &exe, "_main", &entries, &opts).unwrap();
        remember_built_tree(&d, &exe, h, &entries, &Default::default());
        assert!(tree_built_from(&exe, h));

        // Another spec is not the tree that was built.
        let mut other = entries.clone();
        other.insert("_main/pkg/more.txt".to_string(), "pkg/data.txt".to_string());
        assert!(!tree_built_from(&exe, spec_hash("_main", &other, &opts)));

        // A rewritten manifest (same bytes, new modification time) is not trusted.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let manifest = d.join("pkg/tool.runfiles_manifest");
        let bytes = std::fs::read(&manifest).unwrap();
        std::fs::write(&manifest, bytes).unwrap();
        assert!(!tree_built_from(&exe, h));

        // A tree whose sources are missing is not remembered.
        let mut missing = entries.clone();
        missing.insert("_main/pkg/gone.txt".to_string(), "pkg/gone.txt".to_string());
        let hm = spec_hash("_main", &missing, &opts);
        build_runfiles_tree(&d, &exe, "_main", &missing, &opts).unwrap();
        remember_built_tree(&d, &exe, hm, &missing, &Default::default());
        assert!(!tree_built_from(&exe, hm));

        // A failed rebuild forgets the stamp even if the manifest and tree link look the same.
        build_runfiles_tree(&d, &exe, "_main", &entries, &opts).unwrap();
        remember_built_tree(&d, &exe, h, &entries, &Default::default());
        assert!(tree_built_from(&exe, h));
        forget_built_tree(&exe);
        assert!(!tree_built_from(&exe, h));

        // Unresolved-symlink sources are never trusted (the set holds source paths, not keys).
        let mut dangling = entries.clone();
        dangling.insert("_main/pkg/gone.txt".to_string(), "pkg/gone.txt".to_string());
        let hd = spec_hash("_main", &dangling, &opts);
        build_runfiles_tree(&d, &exe, "_main", &dangling, &opts).unwrap();
        let by_key: std::collections::BTreeSet<String> =
            ["_main/pkg/gone.txt".to_string()].into_iter().collect();
        remember_built_tree(&d, &exe, hd, &dangling, &by_key);
        assert!(
            !tree_built_from(&exe, hd),
            "a runfiles key is not a source path"
        );
        let by_source: std::collections::BTreeSet<String> =
            ["pkg/gone.txt".to_string()].into_iter().collect();
        remember_built_tree(&d, &exe, hd, &dangling, &by_source);
        assert!(
            !tree_built_from(&exe, hd),
            "a tree linking an unresolved symlink bakes in its target and is always rebuilt"
        );
        // Even when that symlink exists now: its target could change later.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/elsewhere", d.join("pkg/gone.txt")).unwrap();
            build_runfiles_tree(&d, &exe, "_main", &dangling, &opts).unwrap();
            remember_built_tree(&d, &exe, hd, &dangling, &by_source);
            assert!(!tree_built_from(&exe, hd));
            std::fs::remove_file(d.join("pkg/gone.txt")).unwrap();
        }

        // The tree's MANIFEST disappearing (output tree cleaned) invalidates it too.
        build_runfiles_tree(&d, &exe, "_main", &entries, &opts).unwrap();
        remember_built_tree(&d, &exe, h, &entries, &Default::default());
        assert!(tree_built_from(&exe, h));
        std::fs::remove_dir_all(d.join("pkg/tool.runfiles")).unwrap();
        assert!(!tree_built_from(&exe, h));
        let _ = std::fs::remove_dir_all(&d);
    }
}
