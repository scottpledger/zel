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

//! Process-wide table of analysis objects that Starlark sees as opaque `Host(kind, id)` values:
//! `File` (`Artifact`), `runfiles`, `Target` (a configured target as seen by a dependent rule),
//! and `Args`. Files are interned by (exec path, kind, root) and targets by configured-target identity,
//! so equal values compare/hash equal in depsets and dicts.

use crate::args::ArgsBuilder;
use crate::{Action, Artifact, ArtifactRoot, ConfiguredTarget, Runfiles};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use zel_cmdline::Label;
use zel_starlark::{StructValue, Value};

mod codec;
pub use codec::register_host_codec;

#[derive(Clone)]
pub(crate) enum TemplateDictEntry {
    Literal(String, String),
    Joined {
        key: String,
        values: Value,
        kw: BTreeMap<String, Value>,
    },
}

pub(crate) enum Obj {
    File(Artifact),
    Runfiles(Arc<Runfiles>),
    Target(Arc<ConfiguredTarget>),
    Args(Arc<Mutex<ArgsBuilder>>),
    TemplateDict(Arc<Mutex<Vec<TemplateDictEntry>>>),
    Action(Arc<Action>),
    ExpandedDirectory {
        directory: Artifact,
        children: Vec<Value>,
    },
    AnalysisFailure {
        label: Label,
        message: String,
    },
}

#[derive(Default)]
struct Table {
    items: Vec<Obj>,
    files: HashMap<(String, u8), usize>,
    targets: HashMap<usize, usize>,
    tree_rel: HashMap<String, String>,
    /// Content-hash -> slots of interned `Runfiles` (see [`runfiles_value`]).
    runfiles: HashMap<u64, Vec<usize>>,
    /// Stable identity of a configured target -> its slot (see [`target_value`]).
    target_ids: HashMap<TargetIdentity, usize>,
}

/// What makes two `ConfiguredTarget`s "the same target" for handle purposes: re-analysing a
/// target (new `Arc`) reuses its slot instead of growing the table on every analysis.
#[derive(Clone, PartialEq, Eq, Hash)]
struct TargetIdentity {
    label: String,
    configuration: crate::BuildConfigurationKey,
    aspect_name: Option<String>,
    /// Aspect ids with their parameters (parameterized applications are distinct targets).
    aspect_path: Vec<(usize, String)>,
    rule_class: String,
}

impl TargetIdentity {
    fn of(ct: &ConfiguredTarget) -> Self {
        TargetIdentity {
            label: ct.label.canonical_form(),
            configuration: ct.configuration.clone(),
            aspect_name: ct.aspect_name.clone(),
            aspect_path: ct
                .aspect_path
                .iter()
                .map(|(i, params)| (*i, format!("{params:?}")))
                .collect(),
            rule_class: ct.rule_class.clone(),
        }
    }
}

fn table() -> &'static RwLock<Table> {
    static T: OnceLock<RwLock<Table>> = OnceLock::new();
    T.get_or_init(|| {
        let _ = zel_starlark::HOST_REPR.set(host_repr);
        register_host_codec();
        RwLock::new(Table::default())
    })
}

/// Commands currently running in this process. See [`clear_all`].
static ACTIVE_COMMANDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Marks a command as running for as long as the guard lives, so that [`clear_all`] called by
/// another command in the same process leaves the object table alone. A server runs one command
/// at a time, so this only matters for several servers (tests) sharing one process.
pub fn enter_command() -> CommandGuard {
    ACTIVE_COMMANDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    CommandGuard(())
}

/// See [`enter_command`].
pub struct CommandGuard(());

impl Drop for CommandGuard {
    fn drop(&mut self) {
        ACTIVE_COMMANDS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Drops every interned object (files, runfiles, configured targets, `Args`, ...).
///
/// The table is append-only and ids are never reused, so a server that analyzes under a new
/// configuration (or after an invalidation) would otherwise keep every configured target,
/// artifact and runfiles of every earlier analysis alive for the lifetime of the daemon, on top
/// of the next analysis. Call this once the previous analysis state (the `TargetResolver` and
/// every `ConfiguredTarget` whose providers embed `Host` handles into this table) is gone.
///
/// The table is process-wide, so it is only emptied when no command other than the caller's own
/// is running (see [`enter_command`]): another command's handles would dangle. The check and the
/// clear happen under the table lock, so a command that starts concurrently can only add its
/// objects after the clear. A skipped clear is not lost memory: the next call made while the
/// process is otherwise idle frees everything.
pub fn clear_all() {
    let mut t = table().write().unwrap();
    if ACTIVE_COMMANDS.load(std::sync::atomic::Ordering::SeqCst) > 1 {
        return;
    }
    let old = std::mem::take(&mut *t);
    drop(t);
    drop(old);
}

fn format_file_repr(a: &Artifact) -> String {
    if a.is_source {
        format!("<source file {}>", a.root_relative_path)
    } else {
        format!("<generated file {}>", a.root_relative_path_for_repr())
    }
}

fn host_repr(kind: &str, id: &str) -> Option<String> {
    if kind == "toolchains" {
        return Some(format!("<toolchain_context.resolved_labels: {id}>"));
    }
    let idx: usize = id.parse().ok()?;
    let t = table().read().unwrap();
    if kind == "expanded_directory" {
        if let Some(Obj::ExpandedDirectory {
            directory,
            children,
        }) = t.items.get(idx)
        {
            let dir_str = format_file_repr(directory);
            let kids = children.clone();
            drop(t);
            let kids_str: Vec<String> = kids.iter().map(zel_starlark::Value::repr).collect();
            return Some(format!(
                "ExpandedDirectory(directory = {dir_str}, children = [{}])",
                kids_str.join(", ")
            ));
        }
        return None;
    }
    match (kind, t.items.get(idx)?) {
        ("file", Obj::File(a)) => Some(format_file_repr(a)),
        ("target", Obj::Target(ct)) => {
            if ct.aspect_name.is_some() {
                Some(format!(
                    "<merged target {}>",
                    ct.actual_target_label().canonical_form()
                ))
            } else if ct.is_alias() {
                Some(format!(
                    "<alias target {} of {}>",
                    ct.label.canonical_form(),
                    ct.actual_target_label().canonical_form()
                ))
            } else if ct.rule_class == "source file" {
                Some(format!("<input file target {}>", ct.label.canonical_form()))
            } else if ct.rule_class == "generated file" {
                Some(format!(
                    "<output file target {}>",
                    ct.label.canonical_form()
                ))
            } else {
                Some(format!("<target {}>", ct.label.canonical_form()))
            }
        }
        ("runfiles", Obj::Runfiles(_)) => Some("<runfiles>".to_string()),
        ("args", Obj::Args(_)) => Some("context.args() object".to_string()),
        ("action", Obj::Action(a)) => Some(format!(
            "action '{}'",
            a.progress_message.as_deref().unwrap_or(&a.mnemonic)
        )),
        ("analysis_failure", Obj::AnalysisFailure { label, message }) => Some(format!(
            "<AnalysisFailure({}, {})>",
            label.canonical_form(),
            message
        )),
        _ => None,
    }
}

impl Artifact {
    fn root_relative_path_for_repr(&self) -> String {
        // `<generated file pkg/x>` — Bazel prints the root-relative path.
        self.root_relative_path.path_string().to_string()
    }
}

fn file_key(a: &Artifact) -> (String, u8) {
    (
        a.exec_path.path_string().to_string(),
        (a.is_tree_artifact as u8)
            | ((a.is_unresolved_symlink as u8) << 1)
            | ((a.is_constant_metadata as u8) << 2)
            | ((match a.root {
                ArtifactRoot::Source => 0,
                ArtifactRoot::Bin => 1,
                ArtifactRoot::Genfiles => 2,
                ArtifactRoot::SeparateGenfiles => 3,
            }) << 3),
    )
}

/// Interns an artifact as a Starlark `File` value.
pub fn file_value(a: &Artifact) -> Value {
    let key = file_key(a);
    // Most calls hit an already-interned file: look it up under the shared lock so analysis
    // threads do not serialize on the table, and only take the write lock to insert.
    if let Some(&i) = table().read().unwrap().files.get(&key) {
        return Value::Host("file".into(), i.to_string());
    }
    let mut t = table().write().unwrap();
    if let Some(&i) = t.files.get(&key) {
        return Value::Host("file".into(), i.to_string());
    }
    let i = t.items.len();
    t.items.push(Obj::File(a.clone()));
    t.files.insert(key, i);
    Value::Host("file".into(), i.to_string())
}

/// Interns a `TreeFileArtifact` with its `tree_relative_path` (`FileApi.tree_relative_path`).
pub(crate) fn tree_file_value(a: &Artifact, tree_relative_path: String) -> Value {
    {
        let mut t = table().write().unwrap();
        t.tree_rel
            .insert(a.exec_path.path_string().to_string(), tree_relative_path);
    }
    file_value(a)
}

/// The artifact behind a `File` (or `ExpandedDirectory`) value.
pub fn artifact_of(v: &Value) -> Option<Artifact> {
    let Value::Host(k, id) = v else { return None };
    let t = table().read().unwrap();
    match (k.as_str(), t.items.get(id.parse::<usize>().ok()?)?) {
        ("file", Obj::File(a)) => Some(a.clone()),
        ("expanded_directory", Obj::ExpandedDirectory { directory, .. }) => Some(directory.clone()),
        _ => None,
    }
}

pub(crate) fn file_root_value(path: String, root: crate::ArtifactRoot) -> Value {
    let kind = match root {
        crate::ArtifactRoot::Source => "source",
        crate::ArtifactRoot::Bin => "bin",
        crate::ArtifactRoot::Genfiles | crate::ArtifactRoot::SeparateGenfiles => "genfiles",
    };
    Value::Struct(Arc::new(StructValue::new(BTreeMap::from([
        ("path".to_string(), Value::String(path)),
        (
            "_artifact_root".to_string(),
            Value::String(kind.to_string()),
        ),
    ]))))
}

/// Interns a `Runfiles` by content: re-analysis produces equal runfiles, which must not grow the
/// process-wide table (the daemon would otherwise leak every analysis's runfiles).
pub fn runfiles_value(r: Runfiles) -> Value {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    r.hash(&mut h);
    let key = h.finish();
    let find = |t: &Table| {
        t.runfiles.get(&key).and_then(|slots| {
            slots
                .iter()
                .copied()
                .find(|&i| matches!(&t.items[i], Obj::Runfiles(existing) if **existing == r))
        })
    };
    if let Some(i) = find(&table().read().unwrap()) {
        return Value::Host("runfiles".into(), i.to_string());
    }
    let mut t = table().write().unwrap();
    if let Some(i) = find(&t) {
        return Value::Host("runfiles".into(), i.to_string());
    }
    let i = t.items.len();
    t.items.push(Obj::Runfiles(Arc::new(r)));
    t.runfiles.entry(key).or_default().push(i);
    Value::Host("runfiles".into(), i.to_string())
}

pub fn runfiles_of(v: &Value) -> Option<Arc<Runfiles>> {
    let Value::Host(k, id) = v else { return None };
    if k != "runfiles" {
        return None;
    }
    let t = table().read().unwrap();
    match t.items.get(id.parse::<usize>().ok()?)? {
        Obj::Runfiles(r) => Some(r.clone()),
        _ => None,
    }
}

pub fn target_value(ct: Arc<ConfiguredTarget>) -> Value {
    // The table retains each Arc, so its address cannot be reused for another target.
    let key = Arc::as_ptr(&ct) as usize;
    if let Some(&i) = table().read().unwrap().targets.get(&key) {
        return Value::Host("target".into(), i.to_string());
    }
    // Built before taking the write lock: it formats the aspect parameters.
    let ident = TargetIdentity::of(&ct);
    let mut t = table().write().unwrap();
    if let Some(&i) = t.targets.get(&key) {
        return Value::Host("target".into(), i.to_string());
    }
    // A re-analysed target (equal identity, new `Arc`) takes over the slot of its predecessor, so
    // the table (and the old analysis result it kept alive) stays bounded across invocations.
    if let Some(&i) = t.target_ids.get(&ident) {
        if let Obj::Target(old) = &t.items[i] {
            let old_key = Arc::as_ptr(old) as usize;
            t.targets.remove(&old_key);
        }
        t.items[i] = Obj::Target(ct);
        t.targets.insert(key, i);
        return Value::Host("target".into(), i.to_string());
    }
    let i = t.items.len();
    t.items.push(Obj::Target(ct));
    t.targets.insert(key, i);
    t.target_ids.insert(ident, i);
    Value::Host("target".into(), i.to_string())
}

pub fn target_of(v: &Value) -> Option<Arc<ConfiguredTarget>> {
    let Value::Host(k, id) = v else { return None };
    if k != "target" {
        return None;
    }
    let t = table().read().unwrap();
    match t.items.get(id.parse::<usize>().ok()?)? {
        Obj::Target(c) => Some(c.clone()),
        _ => None,
    }
}

pub(crate) fn args_value(a: ArgsBuilder) -> Value {
    let mut t = table().write().unwrap();
    t.items.push(Obj::Args(Arc::new(Mutex::new(a))));
    Value::Host("args".into(), (t.items.len() - 1).to_string())
}

pub(crate) fn args_of(v: &Value) -> Option<Arc<Mutex<ArgsBuilder>>> {
    let Value::Host(k, id) = v else { return None };
    if k != "args" {
        return None;
    }
    let t = table().read().unwrap();
    match t.items.get(id.parse::<usize>().ok()?)? {
        Obj::Args(a) => Some(a.clone()),
        _ => None,
    }
}

/// `File.<attr>` (`FileApi`).
pub(crate) fn file_attr(a: &Artifact, attr: &str) -> Result<Value, String> {
    Ok(match attr {
        "path" => Value::String(a.exec_path.path_string().to_string()),
        "short_path" => Value::String(a.short_path()),
        "basename" => Value::String(a.basename().to_string()),
        "dirname" => Value::String(a.dirname()),
        "extension" => Value::String(a.extension().to_string()),
        "is_source" => Value::Bool(a.is_source),
        "is_directory" => Value::Bool(a.is_tree_artifact),
        "is_symlink" => Value::Bool(a.is_unresolved_symlink),
        "owner" => Value::Label(a.owner_label.clone()),
        "root" => file_root_value(a.root_path(), a.root),
        "tree_relative_path" => {
            if let Some(rel) = table()
                .read()
                .unwrap()
                .tree_rel
                .get(a.exec_path.path_string())
            {
                Value::String(rel.clone())
            } else {
                return Err(format!(
                    "'tree_relative_path' is only available on files inside a tree artifact; '{}' is not",
                    a.exec_path
                ));
            }
        }
        other => return Err(format!("'File' value has no field or method '{other}'")),
    })
}

/// `ctx.actions.template_dict()`.
pub(crate) fn new_template_dict() -> Value {
    let mut t = table().write().unwrap();
    t.items
        .push(Obj::TemplateDict(Arc::new(Mutex::new(Vec::new()))));
    Value::Host("template_dict".into(), (t.items.len() - 1).to_string())
}

pub(crate) type TemplateDictEntries = Arc<Mutex<Vec<TemplateDictEntry>>>;

pub(crate) fn template_dict_of(v: &Value) -> Option<TemplateDictEntries> {
    let Value::Host(k, id) = v else { return None };
    if k != "template_dict" {
        return None;
    }
    let t = table().read().unwrap();
    match t.items.get(id.parse::<usize>().ok()?)? {
        Obj::TemplateDict(d) => Some(d.clone()),
        _ => None,
    }
}

pub(crate) fn template_dict_entries(id: &str) -> Option<Vec<TemplateDictEntry>> {
    template_dict_of(&Value::Host("template_dict".into(), id.to_string()))
        .map(|d| d.lock().unwrap().clone())
}

pub fn action_value(a: Arc<Action>) -> Value {
    let mut t = table().write().unwrap();
    t.items.push(Obj::Action(a));
    Value::Host("action".into(), (t.items.len() - 1).to_string())
}

pub fn action_of(v: &Value) -> Option<Arc<Action>> {
    let Value::Host(k, id) = v else { return None };
    if k != "action" {
        return None;
    }
    let t = table().read().unwrap();
    match t.items.get(id.parse::<usize>().ok()?)? {
        Obj::Action(a) => Some(a.clone()),
        _ => None,
    }
}

pub(crate) fn expanded_directory_value(directory: Artifact, children: Vec<Value>) -> Value {
    let mut t = table().write().unwrap();
    t.items.push(Obj::ExpandedDirectory {
        directory,
        children,
    });
    Value::Host("expanded_directory".into(), (t.items.len() - 1).to_string())
}

pub(crate) fn expanded_directory_of(v: &Value) -> Option<(Artifact, Vec<Value>)> {
    let Value::Host(k, id) = v else { return None };
    if k != "expanded_directory" {
        return None;
    }
    let t = table().read().unwrap();
    match t.items.get(id.parse::<usize>().ok()?)? {
        Obj::ExpandedDirectory {
            directory,
            children,
        } => Some((directory.clone(), children.clone())),
        _ => None,
    }
}

pub fn analysis_failure_value(label: Label, message: String) -> Value {
    let mut t = table().write().unwrap();
    t.items.push(Obj::AnalysisFailure { label, message });
    Value::Host("analysis_failure".into(), (t.items.len() - 1).to_string())
}

pub fn analysis_failure_of(v: &Value) -> Option<(Label, String)> {
    let Value::Host(k, id) = v else { return None };
    if k != "analysis_failure" {
        return None;
    }
    let t = table().read().unwrap();
    match t.items.get(id.parse::<usize>().ok()?)? {
        Obj::AnalysisFailure { label, message } => Some((label.clone(), message.clone())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BuildConfigurationKey;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    #[test]
    fn clear_all_leaves_the_table_alone_while_another_command_runs() {
        // Two running commands: neither may empty the process-wide table.
        let _first = enter_command();
        let _second = enter_command();
        let ct = Arc::new(ConfiguredTarget::new(
            Label::parse_canonical("//:kept").unwrap(),
            BuildConfigurationKey::target("k8", "fastbuild"),
            "rule".into(),
        ));
        let handle = target_value(ct.clone());
        clear_all();
        assert!(Arc::ptr_eq(&target_of(&handle).unwrap(), &ct));
    }

    #[test]
    fn target_handles_preserve_configured_target_identity() {
        let ct = Arc::new(ConfiguredTarget::new(
            Label::parse_canonical("//:dep").unwrap(),
            BuildConfigurationKey::target("k8", "fastbuild"),
            "rule".into(),
        ));
        let first = target_value(ct.clone());
        let second = target_value(ct.clone());
        let other = Arc::new(ConfiguredTarget::new(
            Label::parse_canonical("//:other").unwrap(),
            BuildConfigurationKey::target("k8", "fastbuild"),
            "rule".into(),
        ));
        let distinct = target_value(other);
        assert_eq!(first, second);
        assert_ne!(first, distinct);
        let hash = |v: &Value| {
            let mut h = DefaultHasher::new();
            v.hash(&mut h);
            h.finish()
        };
        assert_eq!(hash(&first), hash(&second));
        assert!(Arc::ptr_eq(&target_of(&first).unwrap(), &ct));
    }

    #[test]
    fn repeated_analysis_does_not_grow_the_table() {
        let len = || {
            table()
                .read()
                .unwrap()
                .items
                .iter()
                .filter(|o| match o {
                    Obj::Target(t) => t.label.canonical_form().ends_with("leak_probe"),
                    Obj::Runfiles(r) => r.empty_filenames == ["__init__.py"],
                    _ => false,
                })
                .count()
        };
        let mk = |n: &str| {
            Arc::new(ConfiguredTarget::new(
                Label::parse_canonical(n).unwrap(),
                BuildConfigurationKey::target("k8", "fastbuild"),
                "rule".into(),
            ))
        };
        let r = || Runfiles {
            empty_filenames: vec!["__init__.py".into()],
            ..Default::default()
        };
        let first_t = target_value(mk("//:leak_probe"));
        let first_r = runfiles_value(r());
        let before = len();
        for _ in 0..100 {
            // A fresh analysis result for the same target and equal runfiles.
            assert_eq!(target_value(mk("//:leak_probe")), first_t);
            assert_eq!(runfiles_value(r()), first_r);
        }
        assert_eq!(len(), before);
    }

    #[test]
    #[ignore]
    fn bench_runfiles_value_large() {
        let r = Runfiles {
            artifacts: (0..10_000)
                .map(|i| {
                    crate::Artifact::source(
                        zel_vfs::PathFragment::from(
                            format!("pkg/dir{}/file{i}.txt", i % 50).as_str(),
                        ),
                        Label::parse_canonical("//pkg:t").unwrap(),
                    )
                })
                .collect(),
            ..Default::default()
        };
        let t = std::time::Instant::now();
        for _ in 0..20 {
            runfiles_value(r.clone());
        }
        eprintln!("runfiles_value x20 (10k files): {:?}", t.elapsed());
    }

    #[test]
    #[ignore]
    fn bench_parallel_handle_lookups() {
        let files: Vec<Artifact> = (0..2000)
            .map(|i| {
                Artifact::source(
                    zel_vfs::PathFragment::from(format!("bench/p{i}/f.txt").as_str()),
                    Label::parse_canonical("//bench:t").unwrap(),
                )
            })
            .collect();
        let vals: Vec<Value> = files.iter().map(file_value).collect();
        let t = std::time::Instant::now();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..200 {
                        for (f, v) in files.iter().zip(&vals) {
                            assert_eq!(&file_value(f), v);
                            assert!(artifact_of(v).is_some());
                        }
                    }
                });
            }
        });
        eprintln!("8 threads x 400k handle ops: {:?}", t.elapsed());
    }
}
