// Copyright 2026 The Zel Authors. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Applies config-stripped output paths (`--experimental_output_paths=strip`) to a [`Spawn`].
//!
//! The mode gating, the stripping itself and the collision check live in
//! [`zel_sandbox::path_mappers`] (ports of `PathMappers`/`StrippingPathMapper`). This module is
//! the glue the action executor calls: it builds the [`PathMapper`] for an action (falling back to
//! a no-op on path collisions, `PathMappers.create`) and rewrites the spawn's command line and
//! parameter files the way Bazel's `CommandLine.arguments(inputMetadata, pathMapper)` does.

use std::collections::{BTreeMap, HashMap};

use zel_analysis::Artifact;
use zel_sandbox::path_mappers::{
    create_path_mapper, effective_output_paths_mode, OutputPathsMode, PathInput,
};
use zel_sandbox::{PathMapper, Spawn, VirtualInput};
use zel_vfs::{FileSystem, PathFragment};

use crate::digest::DigestFunction;

/// Whether `path` names a parameter file (the same heuristic `--materialize_param_files` uses).
fn is_param_file(path: &str) -> bool {
    path.ends_with(".params") || path.contains("-params") || path.ends_with(".param")
}

/// `PathMappers.create`: the mapper for an action with the given effective mode, or
/// [`PathMapper::Noop`] when path mapping does not apply or two inputs of different
/// configurations would map to the same path with differing contents.
#[allow(clippy::too_many_arguments)]
pub fn path_mapper_for_action(
    mode: OutputPathsMode,
    mnemonic: &str,
    execution_info: &BTreeMap<String, String>,
    inputs: &[Artifact],
    outputs: &[Artifact],
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    digest: DigestFunction,
) -> PathMapper {
    if effective_output_paths_mode(mode, mnemonic, execution_info) != OutputPathsMode::Strip {
        return PathMapper::Noop;
    }
    let Some(primary_output) = outputs.first() else {
        return PathMapper::Noop;
    };
    // Only inputs that could collide need a digest: group by the path below the configuration
    // segment and digest the groups with more than one distinct member.
    let mut groups: HashMap<PathFragment, Vec<&PathFragment>> = HashMap::new();
    for a in inputs.iter().chain(outputs.iter()) {
        if a.exec_path.segment_count() >= 3 {
            let group = groups.entry(a.exec_path.sub_fragment(2)).or_default();
            if !group.contains(&a.exec_path.as_fragment()) {
                group.push(a.exec_path.as_fragment());
            }
        }
    }
    let mut digests: HashMap<&PathFragment, Vec<u8>> = HashMap::new();
    for group in groups.values().filter(|g| g.len() > 1) {
        for path in group {
            if let Ok(bytes) = fs.read_file(&execroot.get_relative(path)) {
                digests.insert(*path, digest.hash(&bytes));
            }
        }
    }
    create_path_mapper(
        mode,
        &primary_output.exec_path,
        inputs.iter().chain(outputs.iter()).map(|a| PathInput {
            exec_path: a.exec_path.as_fragment(),
            digest: digests.get(a.exec_path.as_fragment()).map(Vec::as_slice),
        }),
    )
}

/// Rewrites `spawn` for `mapper`: sets the mapper (so executors stage inputs and outputs at the
/// mapped paths), strips configuration segments from the command line, and replaces parameter
/// file inputs by virtual inputs with stripped contents.
pub fn apply_path_mapper(
    spawn: &mut Spawn,
    mapper: PathMapper,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
) {
    if mapper.is_noop() {
        return;
    }
    spawn.argv = spawn
        .argv
        .iter()
        .map(|arg| mapper.map_heuristically(arg))
        .collect();
    let mut kept = Vec::with_capacity(spawn.inputs.len());
    for input in std::mem::take(&mut spawn.inputs) {
        let mapped = mapper.map(&input);
        if mapped != input && is_param_file(input.path_string()) {
            if let Ok(bytes) = fs.read_file(&execroot.get_relative(&input)) {
                if let Ok(text) = String::from_utf8(bytes) {
                    spawn.virtual_inputs.push(VirtualInput::Bytes {
                        exec_path: mapped,
                        content: mapper.map_heuristically(&text).into_bytes(),
                        executable: false,
                    });
                    continue;
                }
            }
        }
        kept.push(input);
    }
    spawn.inputs = kept;
    spawn.path_mapper = mapper;
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_vfs::InMemoryFileSystem;

    /// A bin-root artifact from `bazel-out/<cfg>/bin/<root-relative>`.
    fn art(exec_path: &str) -> Artifact {
        let segments: Vec<&str> = exec_path.split('/').collect();
        Artifact::derived(
            segments[1],
            PathFragment::create(&segments[3..].join("/")),
            zel_cmdline::Label::parse_canonical("//p:t").unwrap(),
        )
    }

    fn info(keys: &[&str]) -> BTreeMap<String, String> {
        keys.iter()
            .map(|k| (k.to_string(), String::new()))
            .collect()
    }

    fn fs_with(files: &[(&str, &str)]) -> (InMemoryFileSystem, PathFragment) {
        let fs = InMemoryFileSystem::default();
        let root = PathFragment::create("/execroot");
        fs.create_directory_and_parents(&root).unwrap();
        for (p, c) in files {
            let path = root.get_relative_str(p);
            fs.create_directory_and_parents(&path.parent_directory().unwrap())
                .unwrap();
            fs.write_file(&path, c.as_bytes()).unwrap();
        }
        (fs, root)
    }

    #[test]
    fn mapper_is_noop_unless_flag_and_support() {
        let (fs, root) = fs_with(&[]);
        let outs = [art("bazel-out/k8-fastbuild/bin/o")];
        let ins = [art("bazel-out/k8-fastbuild/bin/i")];
        let supports = info(&["supports-path-mapping"]);
        let mk = |mode, info: &BTreeMap<String, String>| {
            path_mapper_for_action(
                mode,
                "Javac",
                info,
                &ins,
                &outs,
                &root,
                &fs,
                DigestFunction::Sha256,
            )
        };
        assert!(mk(OutputPathsMode::Off, &supports).is_noop());
        assert!(mk(OutputPathsMode::Strip, &info(&[])).is_noop());
        assert!(!mk(OutputPathsMode::Strip, &supports).is_noop());
    }

    #[test]
    fn colliding_inputs_with_different_content_disable_mapping() {
        let supports = info(&["supports-path-mapping"]);
        let outs = [art("bazel-out/k8-fastbuild/bin/o")];
        let ins = [
            art("bazel-out/k8-fastbuild/bin/lib/x.jar"),
            art("bazel-out/k8-opt/bin/lib/x.jar"),
        ];
        let run = |a: &str, b: &str| {
            let (fs, root) = fs_with(&[
                ("bazel-out/k8-fastbuild/bin/lib/x.jar", a),
                ("bazel-out/k8-opt/bin/lib/x.jar", b),
            ]);
            path_mapper_for_action(
                OutputPathsMode::Strip,
                "Javac",
                &supports,
                &ins,
                &outs,
                &root,
                &fs,
                DigestFunction::Sha256,
            )
        };
        assert!(!run("same", "same").is_noop());
        assert!(run("one", "two").is_noop());
    }

    #[test]
    fn apply_rewrites_argv_and_param_files() {
        let (fs, root) = fs_with(&[(
            "bazel-out/k8-fastbuild/bin/pkg/lib-0.params",
            "--classpath\nbazel-out/k8-fastbuild/bin/dep/dep.jar\nsrc/A.java\n",
        )]);
        let mapper = PathMapper::Stripping {
            output_root: PathFragment::create("bazel-out"),
        };
        let params = PathFragment::create("bazel-out/k8-fastbuild/bin/pkg/lib-0.params");
        let src = PathFragment::create("src/A.java");
        let mut spawn = Spawn {
            argv: vec![
                "tool".into(),
                "-o".into(),
                "bazel-out/k8-fastbuild/bin/pkg/lib.jar".into(),
                "@bazel-out/k8-fastbuild/bin/pkg/lib-0.params".into(),
                "src/A.java".into(),
            ],
            inputs: vec![params, src.clone()],
            ..Default::default()
        };
        apply_path_mapper(&mut spawn, mapper.clone(), &root, &fs);
        assert_eq!(
            spawn.argv,
            vec![
                "tool",
                "-o",
                "bazel-out/cfg/bin/pkg/lib.jar",
                "@bazel-out/cfg/bin/pkg/lib-0.params",
                "src/A.java"
            ]
        );
        assert_eq!(spawn.inputs, vec![src]);
        assert_eq!(spawn.path_mapper, mapper);
        match &spawn.virtual_inputs[..] {
            [VirtualInput::Bytes {
                exec_path, content, ..
            }] => {
                assert_eq!(
                    exec_path.path_string(),
                    "bazel-out/cfg/bin/pkg/lib-0.params"
                );
                assert_eq!(
                    String::from_utf8_lossy(content),
                    "--classpath\nbazel-out/cfg/bin/dep/dep.jar\nsrc/A.java\n"
                );
            }
            other => panic!("unexpected virtual inputs: {other:?}"),
        }
    }

    #[test]
    fn apply_with_noop_mapper_changes_nothing() {
        let (fs, root) = fs_with(&[]);
        let mut spawn = Spawn {
            argv: vec!["bazel-out/k8-fastbuild/bin/x".into()],
            ..Default::default()
        };
        let before = spawn.clone();
        apply_path_mapper(&mut spawn, PathMapper::Noop, &root, &fs);
        assert_eq!(spawn, before);
    }
}
