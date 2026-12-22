// Copyright 2026 The Bazel Authors. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `dump --memory` (`DumpCommand.dumpSkyframeMemory` and `SkyframeMemoryDumper`).
//!
//! Bazel walks the JVM object graph of each Skyframe value. Native Rust values are not object
//! graphs, so each node is modelled as the objects Bazel would hold for it, named after the
//! Bazel classes (`PackageValue`, `Package`, `Rule`, ...), with the debug rendering length of the
//! underlying value standing in for retained bytes. The output formats follow `DumpCommand` and
//! `SkyframeMemoryDumper`: `N objects, M bytes retained` for `summary`, a JSON map from class
//! name to count or bytes (sorted by value, descending) for `count` / `bytes`, and a JSON map from
//! `SkyKey.getCanonicalName()` to the per-node result for `full`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use zel_skyframe::{InMemoryMemoizingEvaluator, PackageLoadValue, SkyFunctionName, SkyKey};

const SKYFRAME: &str = "com.google.devtools.build.lib.skyframe";
const PACKAGES: &str = "com.google.devtools.build.lib.packages";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Collection {
    Shallow,
    Deep,
    Transitive,
    Full,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Display {
    Summary,
    Count,
    Bytes,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SubjectType {
    StarlarkModule,
    Package,
    ConfiguredTarget,
}

/// `DumpCommand.MemoryMode`.
#[derive(Debug)]
pub(crate) struct MemoryMode {
    pub collection: Collection,
    pub display: Display,
    pub subject: Option<(SubjectType, String)>,
    pub needle: Option<String>,
    pub report_precomputed: bool,
}

impl MemoryMode {
    /// `MemoryModeConverter.convert`. The words themselves are validated by the caller.
    pub(crate) fn parse(input: &str) -> Result<MemoryMode, String> {
        let items: Vec<&str> = input.splitn(3, ':').collect();
        let mut collection = None;
        let mut display = None;
        let mut needle = None;
        let mut report_precomputed = true;
        for word in items[0].split(',') {
            if let Some(n) = word.strip_prefix("needle=") {
                needle = Some(n.to_string());
                continue;
            }
            match word {
                "shallow" => collection = Some(Collection::Shallow),
                "deep" => collection = Some(Collection::Deep),
                "transitive" => collection = Some(Collection::Transitive),
                "full" => collection = Some(Collection::Full),
                "summary" => display = Some(Display::Summary),
                "count" => display = Some(Display::Count),
                "bytes" => display = Some(Display::Bytes),
                "noprecomputed" => report_precomputed = false,
                _ => {}
            }
        }
        let collection = collection.ok_or("No collection type specified")?;
        let display = display.ok_or("No display mode specified")?;
        if collection == Collection::Full {
            return Ok(MemoryMode {
                collection,
                display,
                subject: None,
                needle,
                report_precomputed,
            });
        }
        if items.len() != 3 {
            return Err("Should be in the form: <flags>:<node type>:<node>".to_string());
        }
        let ty = match items[1].to_ascii_uppercase().as_str() {
            "STARLARK_MODULE" => SubjectType::StarlarkModule,
            "PACKAGE" => SubjectType::Package,
            "CONFIGURED_TARGET" => SubjectType::ConfiguredTarget,
            _ => return Err("Invalid subject type".to_string()),
        };
        Ok(MemoryMode {
            collection,
            display,
            subject: Some((ty, items[2].to_string())),
            needle,
            report_precomputed,
        })
    }
}

/// One modelled object of a node: its class, retained bytes and its parent (an index into the
/// node's object list; the node's value is the root).
struct Obj {
    class: String,
    bytes: usize,
    parent: Option<usize>,
}

/// `SkyKey.getCanonicalName()` (`<function>:<argument>`). Package nodes use Bazel's `PACKAGE`
/// function name and print the package repository-less for the main repository
/// (`PACKAGE:a`); keys whose argument is not a file path print it without zel's display
/// brackets. Path-based keys keep their display form.
pub(crate) fn canonical_name(key: &SkyKey) -> String {
    let s = key.to_string();
    let Some((function, arg)) = s.split_once(":[") else {
        return s;
    };
    let Some(arg) = arg.strip_suffix(']') else {
        return s;
    };
    match function {
        "PACKAGE_LOAD" | "PACKAGE" => {
            format!("PACKAGE:{}", arg.strip_prefix("//").unwrap_or(arg))
        }
        "FILE_STATE" | "FILE" | "DIRECTORY_LISTING_STATE" => s,
        _ => format!("{function}:{arg}"),
    }
}

fn value_class(function: &SkyFunctionName) -> String {
    let n = match function.to_string().as_str() {
        "FILE_STATE" => "FileStateValue",
        "FILE" => "FileValue",
        "DIRECTORY_LISTING_STATE" => "DirectoryListingStateValue",
        "PACKAGE_LOOKUP" => "PackageLookupValue",
        "BZL_LOAD" => "BzlLoadValue",
        "CONFIGURED_TARGET" => "ConfiguredTargetValue",
        "ACTION_EXECUTION" => "ActionExecutionValue",
        "PRECOMPUTED" => "PrecomputedValue",
        _ => "SkyValue",
    };
    format!("{SKYFRAME}.{n}")
}

/// The objects of one node, in discovery order (parents before children).
fn node_objects(key: &SkyKey, value: &dyn std::any::Any, debug_len: usize) -> Vec<Obj> {
    let function = key.function_name();
    if function == SkyFunctionName::PACKAGE_LOAD || function == SkyFunctionName::PACKAGE {
        let mut objs = vec![Obj {
            class: format!("{SKYFRAME}.PackageValue"),
            bytes: 16,
            parent: None,
        }];
        let pkg = value
            .downcast_ref::<PackageLoadValue>()
            .and_then(|v| v.0.as_ref().ok())
            .or_else(|| {
                value
                    .downcast_ref::<zel_skyframe::PackageValue>()
                    .and_then(|v| v.package.as_ref())
            });
        let Some(pkg) = pkg else {
            return objs;
        };
        objs.push(Obj {
            class: format!("{PACKAGES}.Package"),
            bytes: debug_len,
            parent: Some(0),
        });
        for t in pkg.targets.values() {
            let class = match t {
                zel_packages::Target::Rule(_) => "Rule",
                zel_packages::Target::InputFile { .. } => "InputFile",
                zel_packages::Target::OutputFile { .. } => "OutputFile",
                zel_packages::Target::PackageGroup { .. } => "PackageGroup",
                zel_packages::Target::EnvironmentGroup { .. } => "EnvironmentGroup",
            };
            objs.push(Obj {
                class: format!("{PACKAGES}.{class}"),
                bytes: format!("{t:?}").len(),
                parent: Some(1),
            });
        }
        return objs;
    }
    let mut objs = vec![Obj {
        class: value_class(&function),
        bytes: debug_len,
        parent: None,
    }];
    if function == SkyFunctionName::BZL_LOAD {
        objs.push(Obj {
            class: "net.starlark.java.eval.Module".to_string(),
            bytes: 32,
            parent: Some(0),
        });
    }
    objs
}

#[derive(Default)]
struct Stats {
    objects: usize,
    bytes: usize,
    count_by_class: BTreeMap<String, usize>,
    bytes_by_class: BTreeMap<String, usize>,
}

impl Stats {
    fn add(&mut self, o: &Obj) {
        self.objects += 1;
        self.bytes += o.bytes;
        *self.count_by_class.entry(o.class.clone()).or_default() += 1;
        *self.bytes_by_class.entry(o.class.clone()).or_default() += o.bytes;
    }
}

fn json_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `SkyframeMemoryDumper.printByClass`.
fn print_by_class(prefix: &str, map: &BTreeMap<String, usize>, out: &mut String) {
    out.push('{');
    let mut sorted: Vec<(&String, &usize)> = map.iter().collect();
    sorted.sort_by(|a, b| b.1.cmp(a.1));
    for (i, (k, v)) in sorted.iter().enumerate() {
        let _ = write!(
            out,
            "{}\n{prefix}  {}: {v}",
            if i == 0 { "" } else { "," },
            json_quote(k)
        );
    }
    let _ = write!(out, "\n{prefix}}}");
}

/// The result of a memory dump: stdout text, plus the needle traces for stderr.
pub(crate) struct MemoryDump {
    pub stdout: String,
    pub stderr: String,
}

pub(crate) fn dump(
    ev: &InMemoryMemoizingEvaluator,
    functions: &[SkyFunctionName],
    mode: &MemoryMode,
) -> Result<MemoryDump, String> {
    let mut nodes: Vec<(SkyKey, std::sync::Arc<dyn zel_skyframe::SkyValue>)> = ev
        .snapshot_values(functions)
        .into_iter()
        .filter(|(k, _)| {
            mode.report_precomputed || k.function_name() != SkyFunctionName::PRECOMPUTED
        })
        .collect();
    // The snapshot is unordered; a stable order keeps the output deterministic.
    nodes.sort_by_key(|(k, _)| k.to_string());
    let objects_of = |k: &SkyKey, v: &std::sync::Arc<dyn zel_skyframe::SkyValue>| {
        node_objects(k, v.as_any(), format!("{v:?}").len())
    };
    let mut stderr = String::new();
    let mut trace = |objs: &[Obj]| {
        let Some(needle) = &mode.needle else {
            return;
        };
        for (i, o) in objs.iter().enumerate() {
            if &o.class != needle {
                continue;
            }
            stderr.push_str("Needle reached by path:\n");
            let mut cur = Some(i);
            while let Some(c) = cur {
                let _ = writeln!(stderr, "  {}", objs[c].class);
                cur = objs[c].parent;
            }
            stderr.push('\n');
        }
    };

    if mode.collection == Collection::Full {
        let mut per_node: BTreeMap<String, (Stats, Vec<Obj>)> = BTreeMap::new();
        for (k, v) in &nodes {
            let objs = objects_of(k, v);
            let mut st = Stats::default();
            for o in &objs {
                st.add(o);
            }
            // A package can be both a `PACKAGE` and a `PACKAGE_LOAD` node here; Bazel has one
            // `PACKAGE` node, so the more complete of the two is reported (and traced).
            match per_node.entry(canonical_name(k)) {
                std::collections::btree_map::Entry::Vacant(e) => {
                    e.insert((st, objs));
                }
                std::collections::btree_map::Entry::Occupied(mut e) => {
                    if st.objects > e.get().0.objects {
                        e.insert((st, objs));
                    }
                }
            }
        }
        for (_, objs) in per_node.values() {
            trace(objs);
        }
        let mut out = String::from("{");
        for (i, (name, (st, _))) in per_node.iter().enumerate() {
            let _ = write!(
                out,
                "{}\n  {}: ",
                if i == 0 { "" } else { "," },
                json_quote(name)
            );
            match mode.display {
                Display::Summary => {
                    let _ = write!(
                        out,
                        "{{ \"objects\": {}, \"bytes\": {} }}",
                        st.objects, st.bytes
                    );
                }
                Display::Count => print_by_class("  ", &st.count_by_class, &mut out),
                Display::Bytes => print_by_class("  ", &st.bytes_by_class, &mut out),
            }
        }
        out.push_str("\n}\n");
        return Ok(MemoryDump {
            stdout: out,
            stderr,
        });
    }

    let (ty, subject) = mode.subject.clone().expect("non-full modes have a subject");
    let wanted = match ty {
        SubjectType::Package => {
            format!("PACKAGE:{}", subject.strip_prefix("//").unwrap_or(&subject))
        }
        SubjectType::StarlarkModule => format!("BZL_LOAD:{subject}"),
        SubjectType::ConfiguredTarget => format!("CONFIGURED_TARGET:{subject}"),
    };
    // Prefer the candidate that models the most objects (a package can be both a `PACKAGE`
    // and a `PACKAGE_LOAD` node here).
    let Some(root) = nodes
        .iter()
        .filter(|(k, _)| canonical_name(k) == wanted)
        .max_by_key(|(k, v)| objects_of(k, v).len())
    else {
        return Err("The requested node is not present".to_string());
    };
    // Transitive closure for `transitive`; the node itself otherwise (a shallow dump excludes
    // the objects of its dependencies, which are separate nodes here, and a deep dump reaches
    // the node's own objects).
    let mut keys: Vec<SkyKey> = vec![root.0.clone()];
    if mode.collection == Collection::Transitive {
        let mut seen: HashSet<SkyKey> = HashSet::new();
        seen.insert(root.0.clone());
        let mut work = vec![root.0.clone()];
        while let Some(k) = work.pop() {
            for d in ev.direct_deps(&k) {
                if seen.insert(d.clone()) {
                    keys.push(d.clone());
                    work.push(d);
                }
            }
        }
    }
    let by_key: BTreeMap<String, &(SkyKey, std::sync::Arc<dyn zel_skyframe::SkyValue>)> =
        nodes.iter().map(|n| (n.0.to_string(), n)).collect();
    let mut stats = Stats::default();
    let mut seen_nodes: BTreeSet<String> = BTreeSet::new();
    for k in &keys {
        let Some((k, v)) = by_key.get(&k.to_string()) else {
            continue;
        };
        if !seen_nodes.insert(k.to_string()) {
            continue;
        }
        let objs = objects_of(k, v);
        trace(&objs);
        for o in &objs {
            stats.add(o);
        }
    }
    let mut out = String::new();
    match mode.display {
        Display::Summary => {
            let _ = write!(
                out,
                "{} objects, {} bytes retained",
                stats.objects, stats.bytes
            );
        }
        Display::Count => print_by_class("", &stats.count_by_class, &mut out),
        Display::Bytes => print_by_class("", &stats.bytes_by_class, &mut out),
    }
    out.push('\n');
    Ok(MemoryDump {
        stdout: out,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_cmdline::PackageIdentifier;

    #[test]
    fn package_nodes_share_bazels_canonical_name() {
        let pkg = PackageIdentifier::create_in_main_repo("a").unwrap();
        assert_eq!(canonical_name(&SkyKey::Package(pkg.clone())), "PACKAGE:a");
        assert_eq!(
            canonical_name(&SkyKey::PackageLoad(pkg.clone())),
            "PACKAGE:a"
        );
        assert_eq!(
            canonical_name(&SkyKey::PackageLookup(pkg)),
            "PACKAGE_LOOKUP://a"
        );
    }

    #[test]
    fn memory_words_follow_the_converter() {
        let m = MemoryMode::parse("deep,summary:package://a").unwrap();
        assert_eq!(m.subject, Some((SubjectType::Package, "//a".to_string())));
        assert!(MemoryMode::parse("full,count").unwrap().subject.is_none());
        assert_eq!(
            MemoryMode::parse("shallow,count").unwrap_err(),
            "Should be in the form: <flags>:<node type>:<node>"
        );
        assert_eq!(
            MemoryMode::parse("count:package://a").unwrap_err(),
            "No collection type specified"
        );
        assert_eq!(
            MemoryMode::parse("deep:package://a").unwrap_err(),
            "No display mode specified"
        );
    }
}
