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

//! `ZEL_ACTION_STATS=1`: a census of the typed actions after analysis (how many, how much of
//! their memory is map and string copies, and how many of those copies are distinct), to size
//! the sharing of per-action data from real object counts instead of heap-profile stack names.

use crate::action::Action;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

/// `BTreeMap<String, String>` nodes hold 11 entries (24 + 24 bytes each) plus bookkeeping.
const MAP_NODE_BYTES: usize = 11 * 48 + 16;

fn map_bytes(m: &BTreeMap<String, String>) -> usize {
    if m.is_empty() {
        return 0;
    }
    let nodes = m.len().div_ceil(6).max(1);
    nodes * MAP_NODE_BYTES + m.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>()
}

#[derive(Default)]
struct MapStat {
    non_empty: usize,
    entries: usize,
    bytes: usize,
    distinct: HashSet<u64>,
    distinct_bytes: usize,
}

impl MapStat {
    fn add(&mut self, m: &BTreeMap<String, String>) {
        if m.is_empty() {
            return;
        }
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        m.hash(&mut h);
        self.non_empty += 1;
        self.entries += m.len();
        let b = map_bytes(m);
        self.bytes += b;
        if self.distinct.insert(h.finish()) {
            self.distinct_bytes += b;
        }
    }

    fn line(&self, name: &str, out: &mut String) {
        let _ = writeln!(
            out,
            "  {name}: {} non-empty, {} entries, ~{:.1} MB; {} distinct (~{:.1} MB if shared)",
            self.non_empty,
            self.entries,
            self.bytes as f64 / 1e6,
            self.distinct.len(),
            self.distinct_bytes as f64 / 1e6
        );
    }
}

#[derive(Default)]
struct StrStat {
    count: usize,
    bytes: usize,
    distinct: HashSet<String>,
}

impl StrStat {
    fn add(&mut self, s: &str) {
        self.count += 1;
        self.bytes += s.len() + 24;
        if self.distinct.len() < 1_000_000 {
            self.distinct.insert(s.to_string());
        }
    }

    fn line(&self, name: &str, out: &mut String) {
        let _ = writeln!(
            out,
            "  {name}: {} strings, ~{:.1} MB (with 24-byte headers); {} distinct",
            self.count,
            self.bytes as f64 / 1e6,
            self.distinct.len()
        );
    }
}

/// A multi-line census of `actions`.
pub fn summary<'a>(actions: impl Iterator<Item = &'a Action> + Clone) -> String {
    let t0 = std::time::Instant::now();
    let flat_n: usize = actions.clone().map(|a| a.inputs.to_vec().len()).sum();
    let flat_ms = t0.elapsed().as_secs_f64() * 1e3;
    let t1 = std::time::Instant::now();
    let flat_n2: usize = actions.clone().map(|a| a.inputs.to_vec().len()).sum();
    let flat_ms2 = t1.elapsed().as_secs_f64() * 1e3;
    let (mut n, mut inputs, mut tools, mut outputs) = (0usize, 0usize, 0usize, 0usize);
    let (mut env, mut exec_req, mut exec_props, mut fixed_env) = (
        MapStat::default(),
        MapStat::default(),
        MapStat::default(),
        MapStat::default(),
    );
    let (mut mnemonic, mut owner_kind, mut owner_config, mut progress) = (
        StrStat::default(),
        StrStat::default(),
        StrStat::default(),
        StrStat::default(),
    );
    let mut with_action_env = 0usize;
    // `ActionKind::Spawn` command lines: the `CommandLineArgs` values (each `size_of` bytes
    // inline), those carrying a param file or deferred vector, and the argument strings.
    let (mut spawns, mut cl_args, mut cl_param, mut cl_deferred) = (0usize, 0usize, 0usize, 0usize);
    let (mut arg_strings, mut arg_bytes) = (0usize, 0usize);
    let mut distinct_args: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut distinct_bytes = 0usize;
    let (mut direct_files, mut shared_sets) = (0usize, 0usize);
    // Distinct input lists, and the pointer-sized cost of one copy of each distinct list.
    let mut lists: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
    for a in actions {
        n += 1;
        inputs += a.inputs.len();
        let (f, st) = a.inputs.shape();
        direct_files += f;
        shared_sets += st;
        {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            for i in &a.inputs {
                i.hash(&mut h);
            }
            lists.insert(h.finish(), a.inputs.len());
        }
        tools += a.tools.len();
        outputs += a.outputs.len();
        env.add(&a.env);
        exec_req.add(&a.execution_requirements);
        exec_props.add(&a.exec_properties);
        if let Some(e) = &a.action_env {
            with_action_env += 1;
            fixed_env.add(e.fixed_env());
        }
        if let crate::action::ActionKind::Spawn { arguments, .. } = &a.kind {
            spawns += 1;
            for c in arguments {
                cl_args += 1;
                cl_param += usize::from(c.param_file.is_some());
                cl_deferred += usize::from(c.deferred.is_some());
                arg_strings += c.args.len();
                arg_bytes += c.args.iter().map(String::len).sum::<usize>();
                for x in &c.args {
                    if distinct_args.insert(x.as_str()) {
                        distinct_bytes += x.len();
                    }
                }
            }
        }
        mnemonic.add(&a.mnemonic);
        owner_kind.add(&a.owner_kind);
        owner_config.add(&a.owner_config);
        if let Some(p) = &a.progress_message {
            progress.add(p);
        }
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "ZEL_ACTION_STATS: {n} actions (size_of Action = {} bytes, ~{:.1} MB inline); inputs {inputs} ({:.1} MB of pointers), tools {tools}, outputs {outputs}; {with_action_env} with an action environment",
        std::mem::size_of::<Action>(),
        (n * std::mem::size_of::<Action>()) as f64 / 1e6,
        (inputs * 8) as f64 / 1e6
    );
    let _ = writeln!(
        out,
        "  input lists: {} distinct of {n}; one copy of each distinct list ~{:.1} MB of pointers",
        lists.len(),
        (lists.values().sum::<usize>() * 8) as f64 / 1e6
    );
    let _ = writeln!(
        out,
        "  inputs held directly: {direct_files} artifacts ({:.1} MB of pointers); shared sets referenced: {shared_sets}",
        (direct_files * 8) as f64 / 1e6
    );
    let _ = writeln!(
        out,
        "  input lists flattened so far: {}",
        crate::action_inputs::FLATTENS.load(std::sync::atomic::Ordering::Relaxed)
    );
    let _ = writeln!(
        out,
        "  flattening every action: {flat_ms:.0} ms first pass, {flat_ms2:.0} ms second ({flat_n}/{flat_n2} artifacts)"
    );
    let _ = writeln!(
        out,
        "  spawn command lines: {spawns} spawns, {cl_args} CommandLineArgs ({} bytes each, ~{:.1} MB inline; {cl_param} with a param file, {cl_deferred} deferred), {arg_strings} argument strings (~{:.1} MB of text + ~{:.1} MB of String headers); {} distinct (~{:.1} MB of text)",
        std::mem::size_of::<crate::action::CommandLineArgs>(),
        (cl_args * std::mem::size_of::<crate::action::CommandLineArgs>()) as f64 / 1e6,
        arg_bytes as f64 / 1e6,
        (arg_strings * 24) as f64 / 1e6,
        distinct_args.len(),
        distinct_bytes as f64 / 1e6
    );
    env.line("env", &mut out);
    exec_req.line("execution_requirements", &mut out);
    exec_props.line("exec_properties", &mut out);
    fixed_env.line("action_env.fixed_env", &mut out);
    mnemonic.line("mnemonic", &mut out);
    owner_kind.line("owner_kind", &mut out);
    owner_config.line("owner_config", &mut out);
    progress.line("progress_message", &mut out);
    out
}
