//! Skymeld: merged analysis and execution (`--experimental_merged_skyframe_analysis_execution`).
//!
//! Mirrors `SkymeldModule.processOptions` (the effective value of the merge flag, with the
//! incompatibility notes Bazel logs) and the `--experimental_skymeld_analysis_overlap_percentage`
//! option of `BuildRequestOptions`.

use crate::exec_phase::{opt_bool, opt_last};
use zel_options::ParsedCommandOptions;
use zel_util::resource_converter::{HostResources, IntegerSpec};

/// The inputs of the Skymeld decision, separated from option parsing so the decision is easy to
/// test.
#[derive(Debug, Clone)]
pub(crate) struct SkymeldInputs {
    pub command: String,
    /// `--experimental_merged_skyframe_analysis_execution`.
    pub flag: bool,
    /// `--build`; false for `--nobuild`.
    pub build: bool,
    /// `--explain` was given.
    pub explain: bool,
    /// The `--package_path` entries.
    pub package_path: Vec<String>,
    /// `--experimental_skyframe_cpu_heavy_skykeys_thread_pool_size` (resolved, never "auto").
    pub cpu_heavy_pool_size: i64,
    /// `--experimental_aquery_dump_after_build_format` or `..._output_file` was given.
    pub aquery_dump: bool,
    /// `--check_licenses`.
    pub check_licenses: bool,
}

/// The effective value of the merge flag, plus the notes Bazel logs for every incompatibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkymeldDecision {
    pub enabled: bool,
    /// Info-level log lines, in the order Bazel emits them (at most one per decision).
    pub notes: Vec<String>,
}

impl SkymeldInputs {
    pub(crate) fn from_parsed(parsed: &ParsedCommandOptions, command: &str) -> Self {
        // `ColonSeparatedOptionListConverter`: always ':'-separated, empty elements kept
        // (only an empty value is an empty list).
        let package_path = opt_last(parsed, "package_path")
            .filter(|s| !s.is_empty())
            .map(|s| s.split(':').map(str::to_string).collect())
            .unwrap_or_default();
        // `CpuResourceConverter`: an integer or a `HOST_CPUS` expression (`HOST_CPUS*0`, ...).
        let cpu_heavy_pool_size = opt_last(
            parsed,
            "experimental_skyframe_cpu_heavy_skykeys_thread_pool_size",
        )
        .and_then(|v| {
            IntegerSpec::CPU
                .convert_with_host(&v, &HostResources::detect_cached())
                .ok()
        })
        .map(i64::from)
        // The default (`HOST_CPUS`) is always positive.
        .unwrap_or(1);
        Self {
            command: command.to_string(),
            flag: opt_bool(
                parsed,
                "experimental_merged_skyframe_analysis_execution",
                true,
            ),
            build: opt_bool(parsed, "build", true),
            explain: opt_last(parsed, "explain").is_some(),
            package_path,
            cpu_heavy_pool_size,
            aquery_dump: opt_last(parsed, "experimental_aquery_dump_after_build_format").is_some()
                || opt_last(parsed, "experimental_aquery_dump_after_build_output_file").is_some(),
            check_licenses: opt_bool(parsed, "check_licenses", false),
        }
    }

    /// `SkymeldModule.processOptions`.
    pub(crate) fn decide(&self) -> SkymeldDecision {
        let mut notes = Vec::new();
        let mut enabled = self.flag;
        let mut ignore = |enabled: &mut bool, note: Option<String>| {
            if let Some(n) = note {
                notes.push(n);
            }
            *enabled = false;
        };
        // `--nobuild` runs no execution, so there is nothing to interleave. `aquery` and `cquery`
        // imply `--nobuild`, which makes a note pointless to the user.
        if enabled && !self.build {
            let note = (!matches!(self.command.as_str(), "aquery" | "cquery")).then(|| {
                "--experimental_merged_skyframe_analysis_execution is incompatible with --nobuild and will be ignored.".to_string()
            });
            ignore(&mut enabled, note);
        }
        if enabled && self.explain {
            ignore(
                &mut enabled,
                Some("--experimental_merged_skyframe_analysis_execution is incompatible with --explain and will be ignored.".to_string()),
            );
        }
        if enabled && self.package_path.len() > 1 {
            ignore(
                &mut enabled,
                Some(format!(
                    "--experimental_merged_skyframe_analysis_execution is incompatible with multiple --package_path ( {}) and its value will be ignored.",
                    self.package_path.join(", ")
                )),
            );
        }
        if enabled && self.cpu_heavy_pool_size <= 0 {
            ignore(
                &mut enabled,
                Some("--experimental_merged_skyframe_analysis_execution is incompatible with a non-positive --experimental_skyframe_cpu_heavy_skykeys_thread_pool_size and its value will be ignored.".to_string()),
            );
        }
        if enabled && self.aquery_dump {
            ignore(
                &mut enabled,
                Some("--experimental_merged_skyframe_analysis_execution is incompatible with generating an aquery dump after builds and its value will be ignored.".to_string()),
            );
        }
        if enabled && self.check_licenses {
            ignore(
                &mut enabled,
                Some("--experimental_merged_skyframe_analysis_execution is incompatible with --check_licenses and its value will be ignored.".to_string()),
            );
        }
        SkymeldDecision { enabled, notes }
    }
}

/// `--experimental_skymeld_analysis_overlap_percentage`: the share of the analysis phase that may
/// overlap with execution, `0..=100` (default 100).
#[allow(dead_code)] // consumed by the analysis watcher in the follow-up PR
pub(crate) fn overlap_percentage(parsed: &ParsedCommandOptions) -> u32 {
    opt_last(parsed, "experimental_skymeld_analysis_overlap_percentage")
        .and_then(|v| v.parse::<i64>().ok())
        .map(|v| v.clamp(0, 100) as u32)
        .unwrap_or(100)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> SkymeldInputs {
        SkymeldInputs {
            command: "build".into(),
            flag: true,
            build: true,
            explain: false,
            package_path: vec!["%workspace%".into()],
            cpu_heavy_pool_size: 4,
            aquery_dump: false,
            check_licenses: false,
        }
    }

    #[test]
    fn enabled_by_default() {
        let d = base().decide();
        assert!(d.enabled);
        assert!(d.notes.is_empty());
    }

    #[test]
    fn flag_off_disables_silently() {
        let d = SkymeldInputs {
            flag: false,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert!(d.notes.is_empty());
    }

    #[test]
    fn nobuild_is_incompatible_but_silent_for_aquery_and_cquery() {
        let d = SkymeldInputs {
            build: false,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert_eq!(
            d.notes,
            ["--experimental_merged_skyframe_analysis_execution is incompatible with --nobuild and will be ignored."]
        );
        for c in ["aquery", "cquery"] {
            let d = SkymeldInputs {
                build: false,
                command: c.into(),
                ..base()
            }
            .decide();
            assert!(!d.enabled && d.notes.is_empty(), "{c}");
        }
    }

    #[test]
    fn explain_multiple_package_path_pool_size_aquery_dump_and_licenses() {
        let d = SkymeldInputs {
            explain: true,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert!(d.notes[0].contains("--explain and will be ignored."));

        let d = SkymeldInputs {
            package_path: vec!["%workspace%".into(), "otherroot".into()],
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert!(d.notes[0].contains(
            "multiple --package_path ( %workspace%, otherroot) and its value will be ignored."
        ));

        let d = SkymeldInputs {
            cpu_heavy_pool_size: 0,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert!(d.notes[0].contains("non-positive"));

        let d = SkymeldInputs {
            aquery_dump: true,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert!(d.notes[0].contains("aquery dump"));

        let d = SkymeldInputs {
            check_licenses: true,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert!(d.notes[0].contains("--check_licenses"));
    }

    #[test]
    fn only_the_first_incompatibility_is_reported() {
        let d = SkymeldInputs {
            build: false,
            explain: true,
            check_licenses: true,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert_eq!(d.notes.len(), 1);
        assert!(d.notes[0].contains("--nobuild"));
    }
}
