// Copyright 2026 The Zel Authors. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Config-stripped execution paths (`--experimental_output_paths=strip`).
//!
//! Port of `PathMappers.java` (effective mode gating, action key fingerprinting) and the path
//! logic of `StrippingPathMapper.java` (`map`, `mapHeuristically`, `isPathStrippable`).
//! <https://github.com/bazelbuild/bazel/issues/6526>

use std::collections::HashMap;

use zel_vfs::PathFragment;

use crate::PathMapper;

/// `StrippingPathMapper.GUID`: added to the action key of path-mapped actions.
pub const STRIPPING_PATH_MAPPER_GUID: &str = "8eb2ad5a-85d4-435b-858f-5c192e91997d";

/// `StrippingPathMapper.FIXED_CONFIG_SEGMENT`.
pub const FIXED_CONFIG_SEGMENT: &str = "cfg";

/// `CoreOptions.OutputPathsMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputPathsMode {
    #[default]
    Off,
    Strip,
}

impl OutputPathsMode {
    /// Parses the value of `--experimental_output_paths`.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "strip" => Some(Self::Strip),
            _ => None,
        }
    }
}

/// `PathMappers.SUPPORTED_MNEMONICS`.
const SUPPORTED_MNEMONICS: &[&str] = &[
    "AndroidLint",
    "CompileAndroidResources",
    "DeJetify",
    "DejetifySrcs",
    "Desugar",
    "DexBuilder",
    "Jetify",
    "JetifySrcs",
    "LinkAndroidResources",
    "MergeAndroidAssets",
    "MergeManifests",
    "ParseAndroidResources",
    "StarlarkAARGenerator",
    "StarlarkMergeCompiledAndroidResources",
    "StarlarkRClassGenerator",
    "Mock action",
];

/// `PathMappers.getEffectiveOutputPathsMode`: the mode that applies to an action based on its
/// mnemonic and execution info. May be [`OutputPathsMode::Strip`] even though path mapping is
/// disabled during execution due to path collisions.
pub fn effective_output_paths_mode<K: AsRef<str>, V>(
    mode: OutputPathsMode,
    mnemonic: &str,
    execution_info: &impl ExecutionInfo<K, V>,
) -> OutputPathsMode {
    if execution_info.has_key("local")
        || (execution_info.has_key("no-sandbox") && execution_info.has_key("no-remote"))
    {
        // Path mapping requires sandboxed or remote execution.
        return OutputPathsMode::Off;
    }
    if mode == OutputPathsMode::Strip
        && (SUPPORTED_MNEMONICS.contains(&mnemonic)
            || execution_info.has_key("supports-path-mapping"))
    {
        return OutputPathsMode::Strip;
    }
    OutputPathsMode::Off
}

/// Key lookup on an execution-info map (`BTreeMap`/`HashMap` of any value type).
pub trait ExecutionInfo<K, V> {
    fn has_key(&self, key: &str) -> bool;
}

impl<K: AsRef<str> + Ord, V> ExecutionInfo<K, V> for std::collections::BTreeMap<K, V> {
    fn has_key(&self, key: &str) -> bool {
        self.keys().any(|k| k.as_ref() == key)
    }
}

impl<K: AsRef<str> + std::hash::Hash + Eq, V> ExecutionInfo<K, V> for HashMap<K, V> {
    fn has_key(&self, key: &str) -> bool {
        self.keys().any(|k| k.as_ref() == key)
    }
}

/// `PathMappers.addToFingerprint`: the strings an action adds to its key when path mapping may
/// apply to it. Empty when the effective mode is `Off`.
pub fn fingerprint_contribution(mode: OutputPathsMode) -> Option<&'static str> {
    (mode == OutputPathsMode::Strip).then_some(STRIPPING_PATH_MAPPER_GUID)
}

/// `StrippingPathMapper.isOutputPath`.
///
/// Unlike Bazel (which would map `bazel-out/stable-status.txt` to `bazel-out/cfg`), requires a
/// configuration segment and at least one more segment below it: files directly under the output
/// root (build status files) are not configuration-qualified.
fn is_output_path(path: &PathFragment, output_root: &PathFragment) -> bool {
    path.starts_with(output_root) && path.segment_count() >= output_root.segment_count() + 2
}

/// `StrippingPathMapper.strip`: `bazel-out/k8-fastbuild/bin/x` -> `bazel-out/cfg/bin/x`.
///
/// Like Bazel, expects at least the root and configuration segments.
pub fn strip(exec_path: &PathFragment) -> PathFragment {
    exec_path
        .sub_fragment_range(0, 1)
        .get_relative_str(FIXED_CONFIG_SEGMENT)
        .get_relative(&exec_path.sub_fragment(2))
}

/// `StrippingPathMapper.map`: strips output paths, leaves everything else untouched.
pub fn strip_if_output_path(path: &PathFragment, output_root: &PathFragment) -> PathFragment {
    if is_output_path(path, output_root) {
        strip(path)
    } else {
        path.clone()
    }
}

/// `StrippingPathMapper.StringStripper.strip`: replaces every `<root>/[\w.-]+/` in `s` by
/// `<root>/cfg/`. Does not touch `bazel-out/x86-fastbuild`, `bazel-out;foo` or a trailing
/// `bazel-out`.
pub fn strip_string(s: &str, output_root: &str) -> String {
    let prefix = format!("{output_root}/");
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find(&prefix) {
        let after = &rest[pos + prefix.len()..];
        let seg_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
            .count();
        if seg_len > 0 && after.as_bytes().get(seg_len) == Some(&b'/') {
            out.push_str(&rest[..pos]);
            out.push_str(&prefix);
            out.push_str(FIXED_CONFIG_SEGMENT);
            out.push('/');
            rest = &after[seg_len + 1..];
        } else {
            // No match here; keep the prefix and continue after its first byte so overlapping
            // candidates are still found (regex scanning semantics).
            out.push_str(&rest[..pos + 1]);
            rest = &rest[pos + 1..];
        }
    }
    out.push_str(rest);
    out
}

/// An action input or output as seen by [`is_path_strippable`].
pub struct PathInput<'a> {
    pub exec_path: &'a PathFragment,
    /// File digest, `None` when unknown.
    pub digest: Option<&'a [u8]>,
}

/// `StrippingPathMapper.isPathStrippable`: false when two distinct inputs from different
/// configurations would map to the same path but have different (or unknown) digests.
pub fn is_path_strippable<'a>(
    inputs: impl IntoIterator<Item = PathInput<'a>>,
    output_root: &PathFragment,
) -> bool {
    let mut root_relative: HashMap<PathFragment, (&'a PathFragment, Option<&'a [u8]>)> =
        HashMap::new();
    for input in inputs {
        if !is_output_path(input.exec_path, output_root) {
            continue;
        }
        // For `bazel-out/k8-fastbuild/bin/foo/bar`, `bin/foo/bar`.
        let key = input.exec_path.sub_fragment(2);
        match root_relative.get(&key) {
            None => {
                root_relative.insert(key, (input.exec_path, input.digest));
            }
            Some((prev_path, prev_digest)) => {
                if *prev_path != input.exec_path
                    && !(matches!((prev_digest, input.digest), (Some(a), Some(b)) if *a == b))
                {
                    return false;
                }
            }
        }
    }
    true
}

/// `PathMappers.create` (path part): the mapper for an action, or [`PathMapper::Noop`] when the
/// effective mode is `Off` or the action's output paths would collide.
pub fn create_path_mapper<'a>(
    effective_mode: OutputPathsMode,
    primary_output: &PathFragment,
    inputs: impl IntoIterator<Item = PathInput<'a>>,
) -> PathMapper {
    if effective_mode != OutputPathsMode::Strip || primary_output.segment_count() < 1 {
        return PathMapper::Noop;
    }
    // This is expected to always be `(bazel|blaze)-out`.
    let output_root = primary_output.sub_fragment_range(0, 1);
    if is_path_strippable(inputs, &output_root) {
        PathMapper::Stripping { output_root }
    } else {
        PathMapper::Noop
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn pf(s: &str) -> PathFragment {
        PathFragment::create(s)
    }

    fn info(keys: &[&str]) -> BTreeMap<String, String> {
        keys.iter()
            .map(|k| (k.to_string(), String::new()))
            .collect()
    }

    #[test]
    fn effective_mode_requires_strip_flag_and_support() {
        let none = info(&[]);
        let supports = info(&["supports-path-mapping"]);
        use OutputPathsMode::*;
        assert_eq!(effective_output_paths_mode(Off, "Javac", &supports), Off);
        assert_eq!(effective_output_paths_mode(Strip, "Genrule", &none), Off);
        assert_eq!(
            effective_output_paths_mode(Strip, "Javac", &supports),
            Strip
        );
        assert_eq!(effective_output_paths_mode(Strip, "Desugar", &none), Strip);
        assert_eq!(
            effective_output_paths_mode(Strip, "Mock action", &none),
            Strip
        );
    }

    #[test]
    fn local_or_unsandboxed_unremote_forces_off() {
        let local = info(&["supports-path-mapping", "local"]);
        let both = info(&["supports-path-mapping", "no-sandbox", "no-remote"]);
        let one = info(&["supports-path-mapping", "no-sandbox"]);
        use OutputPathsMode::*;
        assert_eq!(effective_output_paths_mode(Strip, "Javac", &local), Off);
        assert_eq!(effective_output_paths_mode(Strip, "Javac", &both), Off);
        assert_eq!(effective_output_paths_mode(Strip, "Javac", &one), Strip);
    }

    #[test]
    fn maps_output_paths_only() {
        let m = PathMapper::Stripping {
            output_root: pf("bazel-out"),
        };
        assert_eq!(
            m.map(&pf("bazel-out/k8-fastbuild/bin/pkg/lib.jar"))
                .path_string(),
            "bazel-out/cfg/bin/pkg/lib.jar"
        );
        assert_eq!(
            m.map(&pf("bazel-out/k8-opt-exec-ST-abc/bin/tool"))
                .path_string(),
            "bazel-out/cfg/bin/tool"
        );
        assert_eq!(m.map(&pf("pkg/src.java")).path_string(), "pkg/src.java");
        // Not configuration-qualified: build status files and the root itself.
        for p in [
            "bazel-out/stable-status.txt",
            "bazel-out/k8-fastbuild",
            "bazel-out",
        ] {
            assert_eq!(m.map(&pf(p)).path_string(), p);
        }
        assert_eq!(
            m.map(&pf("external/repo/x.java")).path_string(),
            "external/repo/x.java"
        );
    }

    #[test]
    fn strips_embedded_paths_in_strings() {
        let s = |x: &str| strip_string(x, "bazel-out");
        assert_eq!(
            s("/path/to/compiler bazel-out/x86-fastbuild/foo src/my.src -Dbazel-out/arm-opt/bar"),
            "/path/to/compiler bazel-out/cfg/foo src/my.src -Dbazel-out/cfg/bar"
        );
        // Paths that would not exist without the configuration prefix are unchanged.
        assert_eq!(s("bazel-out/x86-fastbuild"), "bazel-out/x86-fastbuild");
        assert_eq!(s("bazel-out;foo"), "bazel-out;foo");
        assert_eq!(
            s("/path/to/compiler bazel-out"),
            "/path/to/compiler bazel-out"
        );
        assert_eq!(s("bazel-out//x"), "bazel-out//x");
        assert_eq!(
            s("bazel-out/a/bazel-out/b/c"),
            "bazel-out/cfg/bazel-out/cfg/c"
        );
        assert_eq!(s("plain"), "plain");
    }

    #[test]
    fn collisions_with_different_digests_disable_stripping() {
        let a = pf("bazel-out/k8-fastbuild/bin/lib/x.jar");
        let b = pf("bazel-out/k8-opt/bin/lib/x.jar");
        let root = pf("bazel-out");
        fn input<'a>(p: &'a PathFragment, d: Option<&'a [u8]>) -> PathInput<'a> {
            PathInput {
                exec_path: p,
                digest: d,
            }
        }
        // Same digest: allowed.
        assert!(is_path_strippable(
            [input(&a, Some(b"1")), input(&b, Some(b"1"))],
            &root
        ));
        // Different digests: collision.
        assert!(!is_path_strippable(
            [input(&a, Some(b"1")), input(&b, Some(b"2"))],
            &root
        ));
        // Unknown digests: conservative.
        assert!(!is_path_strippable(
            [input(&a, None), input(&b, None)],
            &root
        ));
        // The same input twice is not a collision.
        assert!(is_path_strippable(
            [input(&a, None), input(&a, None)],
            &root
        ));
        // Status files directly under the root are ignored (and must not panic).
        let st1 = pf("bazel-out/stable-status.txt");
        let st2 = pf("bazel-out/volatile-status.txt");
        let root_only = pf("bazel-out");
        assert!(is_path_strippable(
            [
                input(&st1, None),
                input(&st2, None),
                input(&root_only, None)
            ],
            &root
        ));
        // Source files never collide.
        let s1 = pf("a/x");
        let s2 = pf("b/x");
        assert!(is_path_strippable(
            [input(&s1, None), input(&s2, None)],
            &root
        ));
    }

    #[test]
    fn create_falls_back_to_noop() {
        let out = pf("bazel-out/k8-fastbuild/bin/o");
        let a = pf("bazel-out/k8-fastbuild/bin/x");
        let b = pf("bazel-out/k8-opt/bin/x");
        let inputs = |d1: &'static [u8],
                      d2: &'static [u8],
                      a: &'static PathFragment,
                      b: &'static PathFragment| {
            vec![
                PathInput {
                    exec_path: a,
                    digest: Some(d1),
                },
                PathInput {
                    exec_path: b,
                    digest: Some(d2),
                },
            ]
        };
        let (a, b): (&'static PathFragment, &'static PathFragment) =
            (Box::leak(Box::new(a)), Box::leak(Box::new(b)));
        assert!(matches!(
            create_path_mapper(OutputPathsMode::Strip, &out, inputs(b"1", b"1", a, b)),
            PathMapper::Stripping { .. }
        ));
        assert!(
            create_path_mapper(OutputPathsMode::Strip, &out, inputs(b"1", b"2", a, b)).is_noop()
        );
        assert!(create_path_mapper(OutputPathsMode::Off, &out, inputs(b"1", b"1", a, b)).is_noop());
    }

    #[test]
    fn fingerprint_only_when_stripping() {
        assert_eq!(
            fingerprint_contribution(OutputPathsMode::Strip),
            Some(STRIPPING_PATH_MAPPER_GUID)
        );
        assert_eq!(fingerprint_contribution(OutputPathsMode::Off), None);
    }
}

#[cfg(test)]
mod spawn_staging_tests {
    use super::*;
    use crate::{FilesetInputData, Spawn};

    #[test]
    fn fileset_entries_are_staged_at_mapped_paths() {
        let spawn = Spawn {
            path_mapper: PathMapper::Stripping {
                output_root: PathFragment::create("bazel-out"),
            },
            fileset_inputs: vec![FilesetInputData {
                exec_path: PathFragment::create("bazel-out/k8-fastbuild/bin/pkg/fs"),
                symlinks: vec![(
                    PathFragment::create("a.txt"),
                    PathFragment::create("pkg/a.txt"),
                )],
            }],
            ..Default::default()
        };
        let mapping = spawn.build_input_mapping(&PathFragment::empty()).unwrap();
        let keys: Vec<&str> = mapping.keys().map(|k| k.0.path_string()).collect();
        assert_eq!(keys, vec!["bazel-out/cfg/bin/pkg/fs/a.txt"]);
    }
}
