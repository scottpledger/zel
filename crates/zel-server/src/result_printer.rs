//! `BuildResultPrinter.outputTargets` for builds that show top-level aspects (`--aspects`).
//!
//! Without aspects the target result lines keep their existing, simpler handling. With aspects
//! Bazel counts the *non-empty* results of targets and aspects against `--show_result`, prints
//! nothing at all when that budget is exceeded, and drops the `(nothing to build)` lines when
//! there are more results than the budget. The lines are emitted in `BuildResultPrinter` order:
//! succeeded targets, failed targets, succeeded aspects, failed aspects.

use std::collections::HashSet;
use std::sync::Arc;

use zel_analysis::{Artifact, ConfiguredTarget, TopLevelAspect};
use zel_options::ParsedCommandOptions;
use zel_vfs::PathFragment;

use crate::{analysis_phase, exec_phase, loading};

/// Whether a target or aspect built successfully; successes carry the artifacts to print.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Succeeded(Vec<String>),
    Failed,
}

/// The printed result lines, grouped as `BuildResultPrinter` orders them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ResultLines {
    /// More non-empty results than `--show_result`: nothing is printed.
    pub suppressed: bool,
    pub succeeded_targets: Vec<String>,
    pub failed_targets: Vec<String>,
    pub succeeded_aspects: Vec<String>,
    pub failed_aspects: Vec<String>,
}

impl ResultLines {
    /// Lines to print when the build succeeded (nothing failed).
    pub(crate) fn success_lines(&self) -> impl Iterator<Item = &String> {
        self.succeeded_targets.iter().chain(&self.succeeded_aspects)
    }

    /// All lines in `BuildResultPrinter` order.
    pub(crate) fn all_lines(&self) -> impl Iterator<Item = &String> {
        self.succeeded_targets
            .iter()
            .chain(&self.failed_targets)
            .chain(&self.succeeded_aspects)
            .chain(&self.failed_aspects)
    }
}

/// `BuildResultPrinter.outputTargets` for `targets` (label, outcome) and `aspects`
/// (aspect name, base target label, outcome) under `--show_result=max_result_targets`.
pub(crate) fn render(
    max_result_targets: i64,
    targets: &[(String, Outcome)],
    aspects: &[(String, String, Outcome)],
) -> ResultLines {
    let mut lines = ResultLines::default();
    let mut budget = max_result_targets;
    for (_, outcome) in targets {
        match outcome {
            Outcome::Failed => budget -= 1,
            Outcome::Succeeded(files) if !files.is_empty() => budget -= 1,
            Outcome::Succeeded(_) => {}
        }
        if budget < 0 {
            lines.suppressed = true;
            return lines;
        }
    }
    for (_, _, outcome) in aspects {
        match outcome {
            Outcome::Failed => budget -= 1,
            Outcome::Succeeded(files) if !files.is_empty() => budget -= 1,
            Outcome::Succeeded(_) => {}
        }
        if budget < 0 {
            lines.suppressed = true;
            return lines;
        }
    }
    let omit_nothing_to_build = (targets.len() + aspects.len()) as i64 > max_result_targets;
    for (label, outcome) in targets {
        match outcome {
            Outcome::Succeeded(files) if !files.is_empty() => {
                lines
                    .succeeded_targets
                    .push(format!("Target {label} up-to-date:"));
                lines
                    .succeeded_targets
                    .extend(files.iter().map(|f| format!("  {f}")));
            }
            Outcome::Succeeded(_) => {
                if !omit_nothing_to_build {
                    lines
                        .succeeded_targets
                        .push(format!("Target {label} up-to-date (nothing to build)"));
                }
            }
            Outcome::Failed => lines
                .failed_targets
                .push(format!("Target {label} failed to build")),
        }
    }
    for (name, label, outcome) in aspects {
        match outcome {
            Outcome::Succeeded(files) if !files.is_empty() => {
                lines
                    .succeeded_aspects
                    .push(format!("Aspect {name} of {label} up-to-date:"));
                lines
                    .succeeded_aspects
                    .extend(files.iter().map(|f| format!("  {f}")));
            }
            Outcome::Succeeded(_) => {
                if !omit_nothing_to_build {
                    lines.succeeded_aspects.push(format!(
                        "Aspect {name} of {label} up-to-date (nothing to build)"
                    ));
                }
            }
            Outcome::Failed => lines
                .failed_aspects
                .push(format!("Aspect {name} of {label} failed to build")),
        }
    }
    lines
}

/// What [`plan`] needs from the command.
pub(crate) struct PlanInput<'a> {
    pub parsed: &'a ParsedCommandOptions,
    pub roots: &'a [Arc<ConfiguredTarget>],
    pub execroot: &'a PathFragment,
    pub pretty_links: &'a [(String, String)],
    pub failed_targets: &'a HashSet<String>,
    pub failed_printable: &'a HashSet<String>,
    pub failed_aspects: &'a [(String, String)],
}

/// The result lines when some root carries a printable top-level aspect, else `None` (the
/// target-only result lines are produced by the regular printer).
pub(crate) fn plan(input: &PlanInput) -> Option<ResultLines> {
    let parsed = input.parsed;
    // `--hide_aspect_results` filters by aspect name; with the validation aspect that aspect is a
    // validation result rather than something to print.
    let hidden = loading::opt_list(parsed, "hide_aspect_results");
    let validation_aspect = analysis_phase::use_validation_aspect(parsed);
    let printable = |name: &str| {
        !hidden.iter().any(|h| h == name) && (!validation_aspect || name != "ValidateTarget")
    };
    let aspects: Vec<(&ConfiguredTarget, &TopLevelAspect)> = input
        .roots
        .iter()
        .flat_map(|ct| {
            ct.top_level_aspects
                .iter()
                .filter(|a| printable(&a.name))
                .map(move |a| (&**ct, a))
        })
        .collect();
    if aspects.is_empty() {
        return None;
    }
    let show_result = exec_phase::opt_last(parsed, "show_result")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(1);
    let pretty = |a: &Artifact| {
        let full = input.execroot.get_relative(&a.exec_path);
        exec_phase::pretty_path(full.path_string(), input.pretty_links)
    };
    let targets: Vec<(String, Outcome)> = input
        .roots
        .iter()
        .filter(|ct| ct.rule_class != "source file")
        .map(|ct| {
            let label = ct.label.canonical_form();
            let outcome = if input.failed_targets.contains(&label)
                || input.failed_printable.contains(&label)
            {
                Outcome::Failed
            } else {
                Outcome::Succeeded(target_files(parsed, ct, &pretty))
            };
            (label, outcome)
        })
        .collect();
    let aspects: Vec<(String, String, Outcome)> = aspects
        .into_iter()
        .map(|(ct, aspect)| {
            let label = ct.label.canonical_form();
            let outcome = if input
                .failed_aspects
                .iter()
                .any(|(l, name)| *l == label && *name == aspect.name)
            {
                Outcome::Failed
            } else {
                Outcome::Succeeded(aspect_files(parsed, aspect, &pretty))
            };
            (aspect.name.clone(), label, outcome)
        })
        .collect();
    Some(render(show_result, &targets, &aspects))
}

/// The artifacts `ct` itself contributes to `group`: those merged in from top-level aspects
/// belong to the `Aspect ... of ...` lines.
pub(crate) fn target_group_files<'a>(ct: &'a ConfiguredTarget, group: &str) -> Vec<&'a Artifact> {
    let from_aspects: HashSet<&Artifact> = ct
        .top_level_aspects
        .iter()
        .flat_map(|a| a.output_groups.iter())
        .filter(|(g, _)| g == group)
        .flat_map(|(_, files)| files.iter())
        .collect();
    ct.output_groups
        .groups
        .get(group)
        .into_iter()
        .flatten()
        .filter(|a| !from_aspects.contains(a))
        .collect()
}

/// The `up-to-date:` artifacts of a target under `--output_groups` / `--hide_output_group_results`.
pub(crate) fn target_files(
    parsed: &ParsedCommandOptions,
    ct: &ConfiguredTarget,
    pretty: &dyn Fn(&Artifact) -> String,
) -> Vec<String> {
    let requested_output_groups = loading::opt_list(parsed, "output_groups");
    let hide_output_groups = loading::opt_list(parsed, "hide_output_group_results");
    let mut artifacts: Vec<&Artifact> = Vec::new();
    if requested_output_groups.is_empty() {
        artifacts.extend(ct.default_info.files.iter());
    } else {
        let mut seen = HashSet::new();
        for s in &requested_output_groups {
            let bare = s.trim_start_matches(['+', '-']);
            if bare != "default"
                && seen.insert(bare)
                && analysis_phase::selected_group(parsed, bare)
                && !hide_output_groups.iter().any(|h| h == bare)
            {
                artifacts.extend(target_group_files(ct, bare));
            }
        }
        if analysis_phase::selected_group(parsed, "default") {
            artifacts.extend(ct.default_info.files.iter());
        }
    }
    artifacts
        .into_iter()
        .filter(|a| !a.is_source)
        .map(pretty)
        .collect()
}

/// `TopLevelArtifactHelper.getAllArtifactsToBuild(aspect, context)`: the aspect's artifacts in
/// the requested, non-hidden output groups, in output group name order, without duplicates.
fn aspect_files(
    parsed: &ParsedCommandOptions,
    aspect: &TopLevelAspect,
    pretty: &dyn Fn(&Artifact) -> String,
) -> Vec<String> {
    let mut groups: Vec<&(String, Vec<Artifact>)> = aspect
        .output_groups
        .iter()
        .filter(|(g, _)| !g.starts_with('_') && analysis_phase::requested_output_group(parsed, g))
        .collect();
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    let mut seen = HashSet::new();
    groups
        .into_iter()
        .flat_map(|(_, files)| files.iter())
        .filter(|a| !a.is_source && seen.insert(*a))
        .map(pretty)
        .collect()
}

/// A top-level aspect as `AspectCompleteEvent` reports it.
pub(crate) struct BepAspect {
    pub name: String,
    pub success: bool,
    /// The requested, non-hidden output groups (`TargetCompleteEvent.toOutputGroupProtos` skips
    /// groups that are not important), in name order.
    pub groups: Vec<(String, Vec<Artifact>)>,
}

/// The `AspectCompleteEvent`s of the top-level aspects of `roots`, by root label.
pub(crate) fn bep_aspects(
    parsed: &ParsedCommandOptions,
    roots: &[ConfiguredTarget],
    failed_aspects: &[(String, String)],
    validation_failed: &HashSet<String>,
) -> std::collections::HashMap<String, Vec<BepAspect>> {
    let mut out = std::collections::HashMap::new();
    for ct in roots {
        if ct.top_level_aspects.is_empty() {
            continue;
        }
        let label = ct.label.canonical_form();
        let aspects = ct
            .top_level_aspects
            .iter()
            .map(|a| {
                // A failed `ValidateTarget` is tracked with the target (`validation_failed`).
                let failed = failed_aspects
                    .iter()
                    .any(|(l, name)| *l == label && *name == a.name)
                    || (a.name == "ValidateTarget" && validation_failed.contains(&label));
                let success = !failed;
                let mut groups: Vec<(String, Vec<Artifact>)> = a
                    .output_groups
                    .iter()
                    .filter(|(g, _)| {
                        !g.starts_with('_') && analysis_phase::requested_output_group(parsed, g)
                    })
                    .cloned()
                    .collect();
                groups.sort_by(|a, b| a.0.cmp(&b.0));
                BepAspect {
                    name: a.name.clone(),
                    success,
                    groups,
                }
            })
            .collect();
        out.insert(label, aspects);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(files: &[&str]) -> Outcome {
        Outcome::Succeeded(files.iter().map(std::string::ToString::to_string).collect())
    }

    fn target(label: &str, outcome: Outcome) -> (String, Outcome) {
        (label.to_string(), outcome)
    }

    fn aspect(name: &str, label: &str, outcome: Outcome) -> (String, String, Outcome) {
        (name.to_string(), label.to_string(), outcome)
    }

    #[test]
    fn aspect_results_follow_targets_and_omit_nothing_to_build_over_budget() {
        // Default `--show_result=1`: the target and the aspect together are over the budget, so
        // the empty aspect result is dropped while the target's artifacts are kept.
        let lines = render(
            1,
            &[target("//:h", ok(&["bazel-bin/h.txt"]))],
            &[aspect("//:a.bzl%a", "//:h", ok(&[]))],
        );
        assert!(!lines.suppressed);
        assert_eq!(
            lines.all_lines().cloned().collect::<Vec<_>>(),
            vec!["Target //:h up-to-date:", "  bazel-bin/h.txt"]
        );

        let lines = render(
            10,
            &[target("//:h", ok(&["bazel-bin/h.txt"]))],
            &[aspect("//:a.bzl%a", "//:h", ok(&[]))],
        );
        assert_eq!(
            lines.all_lines().cloned().collect::<Vec<_>>(),
            vec![
                "Target //:h up-to-date:",
                "  bazel-bin/h.txt",
                "Aspect //:a.bzl%a of //:h up-to-date (nothing to build)"
            ]
        );
    }

    #[test]
    fn aspect_artifacts_count_against_the_budget() {
        // Target with files plus aspect with files exceeds `--show_result=1`: nothing is printed.
        let lines = render(
            1,
            &[target("//:h", ok(&["bazel-bin/h.txt"]))],
            &[aspect("//:a.bzl%a", "//:h", ok(&["bazel-bin/h.asp"]))],
        );
        assert!(lines.suppressed);
        assert_eq!(lines.all_lines().count(), 0);

        // An empty target result is free, so the aspect's artifacts fit.
        let lines = render(
            1,
            &[target("//:h", ok(&[]))],
            &[aspect("//:a.bzl%a", "//:h", ok(&["bazel-bin/h.asp"]))],
        );
        assert_eq!(
            lines.all_lines().cloned().collect::<Vec<_>>(),
            vec!["Aspect //:a.bzl%a of //:h up-to-date:", "  bazel-bin/h.asp"]
        );
    }

    #[test]
    fn failures_print_in_bazel_order() {
        let lines = render(
            10,
            &[
                target("//:bad", Outcome::Failed),
                target("//:good", ok(&["bazel-bin/good"])),
            ],
            &[
                aspect("//:a.bzl%bad", "//:good", Outcome::Failed),
                aspect("//:a.bzl%fine", "//:good", ok(&["bazel-bin/good.asp"])),
            ],
        );
        assert_eq!(
            lines.all_lines().cloned().collect::<Vec<_>>(),
            vec![
                "Target //:good up-to-date:",
                "  bazel-bin/good",
                "Target //:bad failed to build",
                "Aspect //:a.bzl%fine of //:good up-to-date:",
                "  bazel-bin/good.asp",
                "Aspect //:a.bzl%bad of //:good failed to build",
            ]
        );
        // A failure also takes a unit of the budget.
        assert!(
            render(
                1,
                &[target("//:bad", Outcome::Failed)],
                &[aspect("//:a.bzl%bad", "//:bad", Outcome::Failed)]
            )
            .suppressed
        );
    }
}
