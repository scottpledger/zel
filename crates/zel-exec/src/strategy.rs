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

//! `SpawnStrategyRegistry` / `SpawnStrategyResolver`: which strategy runs which spawn.
//!
//! Precedence for a spawn (`SpawnStrategyRegistry.getStrategies`):
//! 1. `--strategy_regexp` filters against the action's progress message (the last-specified
//!    matching filter wins, an identical filter given twice keeps its last identifiers),
//! 2. `--strategy=Mnemonic=...` / `--genrule_strategy` (the latter registered first, so
//!    `--strategy=Genrule=...` overrides it; last occurrence of a mnemonic wins),
//! 3. `--spawn_strategy` (default `[remote,] worker, sandboxed, local`).
//!
//! The resolver then asks each candidate whether it `canExec` the spawn and picks the first;
//! if none can, `SpawnStrategyResolver`'s error is produced.

use std::collections::BTreeMap;
use zel_options::StrategyPolicy;
use zel_sandbox::{sandbox, Spawn};
use zel_util::java_regex::Regex;

/// A registered strategy implementation (what `toString()` prints in Bazel).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StrategyKind {
    Standalone,
    ProcessWrapperSandbox,
    DarwinSandbox,
    LinuxSandbox,
    Docker,
    WindowsSandbox,
    Worker,
    Remote,
    Dynamic,
}

impl StrategyKind {
    /// For strategies that are not an `AbstractSpawnStrategy` in Bazel (and so cannot back
    /// `--remote_local_fallback_strategy`), the Java class' simple name.
    pub fn non_abstract_spawn_strategy_class(self) -> Option<&'static str> {
        match self {
            StrategyKind::Dynamic => Some("DynamicSpawnStrategy"),
            StrategyKind::Worker => Some("WorkerSpawnStrategy"),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            StrategyKind::Standalone => "standalone",
            StrategyKind::ProcessWrapperSandbox => "processwrapper-sandbox",
            StrategyKind::DarwinSandbox => "darwin-sandbox",
            StrategyKind::LinuxSandbox => "linux-sandbox",
            StrategyKind::Docker => "docker",
            StrategyKind::WindowsSandbox => "windows-sandbox",
            StrategyKind::Worker => "worker",
            StrategyKind::Remote => "remote",
            StrategyKind::Dynamic => "DynamicSpawnStrategy",
        }
    }

    pub fn is_sandboxed(self) -> bool {
        matches!(
            self,
            StrategyKind::ProcessWrapperSandbox
                | StrategyKind::DarwinSandbox
                | StrategyKind::LinuxSandbox
                | StrategyKind::Docker
                | StrategyKind::WindowsSandbox
        )
    }

    /// `SpawnStrategy.canExec` for the strategies whose answer only depends on the spawn. The
    /// `remote`, `worker` (allowlist), and `dynamic` strategies need registry state; use
    /// [`SpawnStrategyRegistry::can_exec`] for them.
    pub fn can_exec(self, spawn: &Spawn) -> bool {
        match self {
            StrategyKind::Standalone => !spawn.uses_path_mapping(),
            k if k.is_sandboxed() => sandbox::may_be_sandboxed(spawn),
            StrategyKind::Worker => {
                (zel_sandbox::worker::supports_workers(&spawn.execution_info)
                    || zel_sandbox::worker::supports_multiplex_workers(&spawn.execution_info))
                    && spawn.has_tools()
            }
            // `RemoteSpawnRunner.canExec` needs to know whether an executor is configured and
            // `DynamicSpawnStrategy.canExec` the dynamic strategy lists: both are answered by
            // `SpawnStrategyRegistry::can_exec`.
            StrategyKind::Remote => zel_remote::spawn_runner::may_be_executed_remotely(spawn),
            StrategyKind::Dynamic => true,
            _ => false,
        }
    }
}

/// `--experimental_use_windows_sandbox` mode (`auto`, `no`, `yes`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowsSandboxMode {
    #[default]
    Auto,
    No,
    Yes,
}

impl WindowsSandboxMode {}

impl std::str::FromStr for WindowsSandboxMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "no" | "false" | "0" | "n" | "f" => Ok(Self::No),
            "yes" | "true" | "1" | "y" | "t" => Ok(Self::Yes),
            other => Err(format!(
                "Invalid --experimental_use_windows_sandbox value: '{other}'"
            )),
        }
    }
}

/// Searches `PATH` in `client_env` for `docker` or `docker.exe` (`SandboxModule.getPathToDockerClient`).
pub fn find_docker_client(client_env: &BTreeMap<String, String>) -> Option<std::path::PathBuf> {
    if cfg!(windows) {
        return crate::windows_env::resolve_windows_executable("docker", client_env);
    }
    let path = client_env.get("PATH")?;
    for elem in path.split(':').map(str::trim).filter(|s| !s.is_empty()) {
        let dir = std::path::Path::new(elem);
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s == "docker" || s == "docker.exe" {
                return Some(entry.path());
            }
        }
    }
    None
}

/// Validates Windows sandbox availability (`SandboxModule.shouldUseWindowsSandbox`).
pub fn should_use_windows_sandbox(
    mode: WindowsSandboxMode,
    binary: &std::path::Path,
) -> Result<bool, String> {
    // Never execute the helper when the sandbox is disabled.
    if mode == WindowsSandboxMode::No {
        return Ok(false);
    }
    let valid = sandbox::windows_sandbox_supported(binary);
    match mode {
        WindowsSandboxMode::No => Ok(false),
        WindowsSandboxMode::Auto => Ok(valid),
        WindowsSandboxMode::Yes => {
            if !valid {
                Err(format!(
                    "windows-sandbox explicitly requested but \"{}\" could not be found or is not valid",
                    binary.display()
                ))
            } else {
                Ok(true)
            }
        }
    }
}

/// What this process can offer, determined at startup like `SandboxModule.setup`.
#[derive(Debug, Clone)]
pub struct StrategyAvailability {
    pub process_wrapper_sandbox: bool,
    pub darwin_sandbox: bool,
    pub linux_sandbox: bool,
    pub docker: bool,
    pub windows_sandbox: bool,
    pub remote: bool,
    /// A remote executor is configured (`RemoteModule.shouldEnableRemoteExecution`): the `remote`
    /// strategy can then execute spawns and joins the default strategy list.
    pub remote_exec: bool,
    /// `--internal_spawn_scheduler` / `--experimental_spawn_scheduler` (registers `dynamic`).
    pub dynamic: bool,
    /// `--experimental_worker_allowlist`: non-empty restricts worker strategy to listed mnemonics.
    pub worker_allowlist: Vec<String>,
    /// Target OS (`std::env::consts::OS`); Windows omits `sandboxed` from default list.
    pub target_os: &'static str,
}

impl Default for StrategyAvailability {
    fn default() -> Self {
        Self {
            process_wrapper_sandbox: false,
            darwin_sandbox: false,
            linux_sandbox: false,
            docker: false,
            windows_sandbox: false,
            remote: false,
            remote_exec: false,
            dynamic: false,
            worker_allowlist: Vec::new(),
            target_os: std::env::consts::OS,
        }
    }
}

impl StrategyAvailability {
    /// Detects the sandbox support of this host.
    pub fn detect() -> Self {
        Self {
            process_wrapper_sandbox: sandbox::process_wrapper_supported(),
            darwin_sandbox: sandbox::darwin_sandbox_supported(),
            linux_sandbox: sandbox::linux_sandbox_supported(),
            docker: false,
            windows_sandbox: false,
            // `RemoteModule` always registers `remote` (a placeholder that cannot execute
            // anything unless an executor is configured).
            remote: true,
            remote_exec: false,
            // `--internal_spawn_scheduler` defaults to true.
            dynamic: true,
            worker_allowlist: Vec::new(),
            target_os: std::env::consts::OS,
        }
    }
}

/// Parsed strategy flags.
#[derive(Debug, Clone)]
pub struct StrategyOptions {
    /// `--spawn_strategy` values, comma-split and concatenated in command-line order.
    pub spawn_strategy: Vec<String>,
    pub genrule_strategy: Vec<String>,
    /// `--strategy=Mnemonic=a,b` in command-line order.
    pub strategy: Vec<(String, Vec<String>)>,
    /// `--strategy_regexp=<filter>=a,b` in command-line order.
    pub strategy_regexp: Vec<(String, Vec<String>)>,
    /// `--dynamic_local_strategy=[mnemonic=]a,b` (empty mnemonic = fallback for all).
    pub dynamic_local: Vec<(String, Vec<String>)>,
    /// `--dynamic_remote_strategy=[mnemonic=]a,b`.
    pub dynamic_remote: Vec<(String, Vec<String>)>,
    /// `--experimental_local_lockfree_output`: adds `standalone` to the default dynamic local list.
    pub local_lockfree_output: bool,
    /// `--remote_local_fallback_strategy` (default `local`; an empty value is an unknown identifier).
    pub remote_local_fallback_strategy: String,
    /// `InvocationPolicy.strategy_policy`: allowlists applied by the registry.
    pub policy: StrategyPolicy,
    /// `--allowed_strategies_by_exec_platform=<label>=a,b` in command-line order.
    pub allowed_by_exec_platform: Vec<(String, Vec<String>)>,
}

impl Default for StrategyOptions {
    fn default() -> Self {
        Self {
            spawn_strategy: Vec::new(),
            genrule_strategy: Vec::new(),
            strategy: Vec::new(),
            strategy_regexp: Vec::new(),
            dynamic_local: Vec::new(),
            dynamic_remote: Vec::new(),
            local_lockfree_output: false,
            // `--remote_local_fallback_strategy` defaults to `local`.
            remote_local_fallback_strategy: "local".to_string(),
            policy: StrategyPolicy::default(),
            allowed_by_exec_platform: Vec::new(),
        }
    }
}

fn split_commas(v: &str) -> Vec<String> {
    v.split(',').map(std::string::ToString::to_string).collect()
}

/// `Converters.StringToStringListConverter` (`[name=]v1[,v2...]`, empty names allowed).
pub fn parse_name_to_list(_flag: &str, v: &str) -> Result<(String, Vec<String>), String> {
    match v.split_once('=') {
        Some((k, val)) => Ok((k.to_string(), split_commas(val))),
        None => Ok((String::new(), split_commas(v))),
    }
}

impl StrategyOptions {
    /// Adds the dynamic-execution flags (`--dynamic_local_strategy`, `--dynamic_remote_strategy`).
    pub fn with_dynamic(mut self, local: &[String], remote: &[String]) -> Result<Self, String> {
        for v in local {
            self.dynamic_local
                .push(parse_name_to_list("dynamic_local_strategy", v)?);
        }
        for v in remote {
            self.dynamic_remote
                .push(parse_name_to_list("dynamic_remote_strategy", v)?);
        }
        Ok(self)
    }

    /// Builds the options from the raw flag values (`--spawn_strategy` etc.). Errors use the
    /// option converters' messages.
    pub fn from_raw(
        spawn_strategy: &[String],
        genrule_strategy: &[String],
        strategy: &[String],
        strategy_regexp: &[String],
    ) -> Result<Self, String> {
        let mut o = StrategyOptions::default();
        for v in spawn_strategy {
            o.spawn_strategy.extend(split_commas(v));
        }
        for v in genrule_strategy {
            o.genrule_strategy.extend(split_commas(v));
        }
        for v in strategy {
            o.strategy.push(parse_name_to_list("strategy", v)?);
        }
        for v in strategy_regexp {
            let (k, val) = v.split_once('=').ok_or_else(|| {
                format!("Invalid value for --strategy_regexp: '{v}': Variable definition must be in the form of a 'name=value' assignment")
            })?;
            if k.is_empty() {
                return Err(format!(
                    "Invalid value for --strategy_regexp: '{v}': Variable name must not be empty"
                ));
            }
            o.strategy_regexp.push((k.to_string(), split_commas(val)));
        }
        Ok(o)
    }
}

/// `RegexFilter`: inclusion/exclusion regexes matched with `java.util.regex.Matcher.find()`
/// over an atomic-group union `(?:(?>pat_a)|(?>pat_b)|...)`.
#[derive(Debug, Clone)]
pub struct RegexFilter {
    inclusion: Option<Regex>,
    exclusion: Option<Regex>,
    pub original: String,
    /// Canonical identity (sorted, deduped patterns) used for filter equality.
    identity: (Vec<String>, Vec<String>),
}

impl RegexFilter {
    /// `RegexFilterConverter.convert`.
    pub fn convert(input: &str) -> Result<Self, String> {
        if input.starts_with("--") {
            return Err(format!(
                "Failed to build filter: value looks like another flag ({input}). Either escape the value with \"\\-\\-\", or pass an explicit value to the flag."
            ));
        }
        let (mut inc, mut exc) = (Vec::new(), Vec::new());
        // `input.split("(?<!\\\\),")`: split on ',' not preceded by '\', dropping trailing empty strings.
        let mut pieces = Vec::new();
        let mut cur = String::new();
        let chars: Vec<char> = input.chars().collect();
        for (i, &c) in chars.iter().enumerate() {
            if c == ',' && !(i > 0 && chars[i - 1] == '\\') {
                pieces.push(std::mem::take(&mut cur));
            } else {
                cur.push(c);
            }
        }
        pieces.push(cur);
        while pieces.len() > 1 && pieces.last().is_some_and(std::string::String::is_empty) {
            pieces.pop();
        }
        for p in pieces {
            let mut p = p.replace("\\,", ",");
            let excluded = p.starts_with('-');
            if excluded || p.starts_with('+') {
                p.remove(0);
            }
            if !p.is_empty() {
                (if excluded { &mut exc } else { &mut inc }).push(p);
            }
        }
        let compile_union = |mut v: Vec<String>| -> Result<(Vec<String>, Option<Regex>), String> {
            v.sort();
            v.dedup();
            if v.is_empty() {
                return Ok((v, None));
            }
            let combined = format!("(?:(?>{}))", v.join(")|(?>"));
            let r = Regex::new(&combined)
                .map_err(|e| format!("Failed to build valid regular expression: {e}"))?;
            Ok((v, Some(r)))
        };
        let (inc_id, inclusion) = compile_union(inc)?;
        let (exc_id, exclusion) = compile_union(exc)?;
        Ok(Self {
            inclusion,
            exclusion,
            original: input.to_string(),
            identity: (inc_id, exc_id),
        })
    }

    /// `isIncluded`: not matching any exclusion and matching some inclusion (if any).
    pub fn is_included(&self, value: &str) -> bool {
        if let Some(ex) = &self.exclusion {
            if ex.find(value).is_some() {
                return false;
            }
        }
        match &self.inclusion {
            None => true,
            Some(inc) => inc.find(value).is_some(),
        }
    }
}

impl PartialEq for RegexFilter {
    fn eq(&self, o: &Self) -> bool {
        self.identity == o.identity
    }
}

/// `String.hashCode()`.
fn java_hash(s: &str) -> i32 {
    let mut h: i32 = 0;
    for u in s.encode_utf16() {
        h = h.wrapping_mul(31).wrapping_add(u as i32);
    }
    h
}

/// Iteration order of a `java.util.HashMap<String, _>` filled with `keys` in order.
fn java_hashmap_order(keys: &[String]) -> Vec<String> {
    let mut cap = 16usize;
    let mut n = 0usize;
    let mut uniq: Vec<&String> = Vec::new();
    for k in keys {
        if !uniq.contains(&k) {
            uniq.push(k);
            n += 1;
            while n > cap * 3 / 4 {
                cap *= 2;
            }
        }
    }
    let mut v: Vec<(usize, usize, &String)> = uniq
        .iter()
        .enumerate()
        .map(|(i, k)| {
            let h = java_hash(k) as u32;
            let h = h ^ (h >> 16);
            ((h as usize) & (cap - 1), i, *k)
        })
        .collect();
    v.sort();
    v.into_iter().map(|(_, _, k)| k.clone()).collect()
}

#[derive(Debug)]
pub struct SpawnStrategyRegistry {
    /// identifier -> implementation (later registrations win).
    identifier_to_kind: Vec<(String, StrategyKind)>,
    default_strategies: Vec<StrategyKind>,
    mnemonic_to_strategies: BTreeMap<String, Vec<StrategyKind>>,
    /// In priority order (last specified first), deduplicated by filter identity.
    regex_filters: Vec<(RegexFilter, Vec<StrategyKind>, Vec<String>)>,
    /// Local / remote branch strategies of dynamic execution per mnemonic (`""` = all others).
    dynamic_local: BTreeMap<String, Vec<StrategyKind>>,
    dynamic_remote: BTreeMap<String, Vec<StrategyKind>>,
    remote_local_fallback: StrategyKind,
    policy: StrategyPolicy,
    remote_exec: bool,
    worker_allowlist: Vec<String>,
    /// `--allowed_strategies_by_exec_platform`: normalized platform label -> allowed strategies
    /// (repeated flags for one platform accumulate).
    platform_filters: BTreeMap<String, Vec<StrategyKind>>,
}

/// The execution platform of spawns that name none: the host platform.
const HOST_PLATFORM: &str = "@@platforms//host:host";

fn normalize_platform_label(l: &str) -> String {
    l.trim_start_matches('@').to_string()
}

impl SpawnStrategyRegistry {
    /// The strategies registered by the modules, in `Bazel.BAZEL_MODULES` order: remote, worker,
    /// standalone (`standalone`, `local`), sandbox (`processwrapper-sandbox`, `docker`,
    /// `linux-sandbox`, `darwin-sandbox`, `windows-sandbox`, each non-docker also `sandboxed`;
    /// later wins), dynamic (`dynamic`, `dynamic_worker`).
    fn registrations(av: &StrategyAvailability) -> Vec<(String, StrategyKind)> {
        let mut r: Vec<(String, StrategyKind)> = Vec::new();
        let mut reg = |k: StrategyKind, ids: &[&str]| {
            for i in ids {
                r.push((i.to_string(), k));
            }
        };
        if av.remote {
            reg(StrategyKind::Remote, &["remote"]);
        }
        reg(StrategyKind::Worker, &["worker"]);
        reg(StrategyKind::Standalone, &["standalone", "local"]);
        if av.process_wrapper_sandbox {
            reg(
                StrategyKind::ProcessWrapperSandbox,
                &["sandboxed", "processwrapper-sandbox"],
            );
        }
        if av.docker {
            reg(StrategyKind::Docker, &["docker"]);
        }
        if av.linux_sandbox {
            reg(StrategyKind::LinuxSandbox, &["sandboxed", "linux-sandbox"]);
        }
        if av.darwin_sandbox {
            reg(
                StrategyKind::DarwinSandbox,
                &["sandboxed", "darwin-sandbox"],
            );
        }
        if av.windows_sandbox {
            reg(
                StrategyKind::WindowsSandbox,
                &["sandboxed", "windows-sandbox"],
            );
        }
        if av.dynamic {
            reg(StrategyKind::Dynamic, &["dynamic", "dynamic_worker"]);
        }
        r
    }

    fn lookup(map: &[(String, StrategyKind)], id: &str) -> Option<StrategyKind> {
        map.iter().rev().find(|(i, _)| i == id).map(|(_, k)| *k)
    }

    fn to_strategies(
        map: &[(String, StrategyKind)],
        ids: &[String],
        request: &str,
    ) -> Result<Vec<StrategyKind>, String> {
        let mut out = Vec::new();
        for id in ids {
            if id.is_empty() {
                continue;
            }
            match Self::lookup(map, id) {
                Some(k) => out.push(k),
                None => {
                    let keys: Vec<String> = map.iter().map(|(i, _)| i.clone()).collect();
                    return Err(format!(
                        "'{id}' was requested for {request} but no strategy with that identifier was registered. Valid values are: [{}]",
                        java_hashmap_order(&keys).join(", ")
                    ));
                }
            }
        }
        Ok(out)
    }

    /// `BazelStrategyModule.registerSpawnStrategies` + `Builder.build()`.
    pub fn build(opts: &StrategyOptions, av: &StrategyAvailability) -> Result<Self, String> {
        let map = Self::registrations(av);
        // Default strategies.
        let mut spawn_strategies: Vec<String> = opts
            .spawn_strategy
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        if spawn_strategies.is_empty() {
            if av.remote_exec {
                spawn_strategies.push("remote".into());
            }
            spawn_strategies.push("worker".into());
            // Windows omits `sandboxed` from the default strategy list even when windows-sandbox is registered.
            if av.target_os != "windows"
                && (av.process_wrapper_sandbox || av.linux_sandbox || av.darwin_sandbox)
            {
                spawn_strategies.push("sandboxed".into());
            }
            spawn_strategies.push("local".into());
        }
        let spawn_strategies = opts.policy.mnemonic_policy.apply_default(&spawn_strategies);
        let default_strategies =
            Self::to_strategies(&map, &spawn_strategies, "explicit default strategies")?;

        // Mnemonic filters: Genrule first so `--strategy=Genrule=` overrides it; last wins.
        let mut mnemonic_ids: Vec<(String, Vec<String>)> =
            vec![("Genrule".to_string(), opts.genrule_strategy.clone())];
        mnemonic_ids.extend(opts.strategy.iter().cloned());
        let mut mnemonic_to_strategies: BTreeMap<String, Vec<StrategyKind>> = BTreeMap::new();
        let mut last: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (m, ids) in mnemonic_ids {
            last.insert(m, ids);
        }
        for (m, ids) in last {
            let ids = opts.policy.mnemonic_policy.apply(&m, &ids);
            let ks = Self::to_strategies(&map, &ids, &format!("mnemonic {m}"))?;
            if !ks.is_empty() && !m.is_empty() {
                mnemonic_to_strategies.insert(m, ks);
            }
        }

        // Description filters: reversed, first of each distinct filter wins.
        let mut regex_filters: Vec<(RegexFilter, Vec<StrategyKind>, Vec<String>)> = Vec::new();
        for (f, ids) in opts.strategy_regexp.iter().rev() {
            let filter = RegexFilter::convert(f)
                .map_err(|e| format!("Invalid value for --strategy_regexp: {e}"))?;
            if regex_filters.iter().any(|(g, _, _)| *g == filter) {
                continue;
            }
            let ks = Self::to_strategies(&map, ids, &format!("filter {}", filter.original))?;
            regex_filters.push((filter, ks, ids.clone()));
        }
        // Dynamic execution branches (`DynamicExecutionModule.registerSpawnStrategies`).
        let mut dynamic_local = BTreeMap::new();
        let mut dynamic_remote = BTreeMap::new();
        if av.dynamic {
            let throw_if_dynamic = |ids: &[String], flag: &str| -> Result<(), String> {
                if ids.iter().any(|i| i == "dynamic" || i == "dynamic_worker") {
                    return Err(format!(
                        "Cannot use strategy [dynamic, dynamic_worker] in flag {flag} as it would create a cycle during execution"
                    ));
                }
                Ok(())
            };
            let mut local_ids: BTreeMap<String, Vec<String>> = BTreeMap::new();
            let mut defaults = vec!["worker".to_string()];
            if map.iter().any(|(i, _)| i == "sandboxed") {
                defaults.push("sandboxed".into());
            }
            if opts.local_lockfree_output {
                defaults.push("standalone".into());
            }
            local_ids.insert(String::new(), defaults);
            for (m, ids) in &opts.dynamic_local {
                throw_if_dynamic(ids, "--dynamic_local_strategy")?;
                local_ids.insert(m.clone(), ids.clone());
            }
            for (m, ids) in local_ids {
                let ids = opts.policy.dynamic_local_policy.apply(&m, &ids);
                let ks = Self::to_strategies(&map, &ids, &format!("local mnemonic {m}"))?;
                dynamic_local.insert(m, ks);
            }
            let mut remote_ids: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (m, ids) in &opts.dynamic_remote {
                throw_if_dynamic(ids, "--dynamic_remote_strategy")?;
                remote_ids.insert(m.clone(), ids.clone());
            }
            if opts.dynamic_remote.is_empty() {
                remote_ids.insert(String::new(), vec!["remote".into()]);
            }
            for (m, ids) in remote_ids {
                let ids = opts.policy.dynamic_remote_policy.apply(&m, &ids);
                let ks = Self::to_strategies(&map, &ids, &format!("remote mnemonic {m}"))?;
                dynamic_remote.insert(m, ks);
            }
        }
        // `SpawnStrategyRegistry.Builder.build`: the fallback must name a registered strategy (an empty
        // identifier included) that is an `AbstractSpawnStrategy`; the policy does not filter it.
        let fb_id = opts.remote_local_fallback_strategy.as_str();
        let remote_local_fallback = Self::lookup(&map, fb_id).ok_or_else(|| {
            let keys: Vec<String> = map.iter().map(|(i, _)| i.clone()).collect();
            format!(
                "'{fb_id}' was requested for remote fallback strategy but no strategy with that identifier was registered. Valid values are: [{}]",
                java_hashmap_order(&keys).join(", ")
            )
        })?;
        if let Some(class) = remote_local_fallback.non_abstract_spawn_strategy_class() {
            return Err(format!(
                "'{class}' was requested for the remote fallback strategy but is not an abstract spawn strategy (which is required for remote fallback execution)."
            ));
        }
        let mut platform_filters: BTreeMap<String, Vec<StrategyKind>> = BTreeMap::new();
        for (label, ids) in &opts.allowed_by_exec_platform {
            let kinds = Self::to_strategies(&map, ids, "allowed strategies by exec platform")?;
            let entry = platform_filters
                .entry(normalize_platform_label(label))
                .or_default();
            for k in kinds {
                if !entry.contains(&k) {
                    entry.push(k);
                }
            }
        }
        Ok(Self {
            platform_filters,
            identifier_to_kind: map,
            default_strategies,
            mnemonic_to_strategies,
            regex_filters,
            dynamic_local,
            dynamic_remote,
            remote_local_fallback,
            policy: opts.policy.clone(),
            remote_exec: av.remote_exec,
            worker_allowlist: av.worker_allowlist.clone(),
        })
    }

    /// Whether a remote executor is configured (`RemoteModule.shouldEnableRemoteExecution`).
    pub fn remote_exec_enabled(&self) -> bool {
        self.remote_exec
    }

    /// `SpawnStrategy.canExec` including the registry-dependent `remote`, `worker`, and `dynamic` ones.
    pub fn can_exec(&self, kind: StrategyKind, spawn: &Spawn) -> bool {
        match kind {
            StrategyKind::Remote => self.remote_exec && kind.can_exec(spawn),
            StrategyKind::Worker => {
                kind.can_exec(spawn)
                    && (self.worker_allowlist.is_empty()
                        || self
                            .worker_allowlist
                            .contains(&zel_sandbox::worker::worker_key_mnemonic(spawn)))
            }
            StrategyKind::Dynamic => {
                self.dynamic_can_exec_local(spawn).is_some()
                    || self.dynamic_can_exec_remote(spawn).is_some()
            }
            k => k.can_exec(spawn),
        }
    }

    fn dynamic_list<'a>(
        map: &'a BTreeMap<String, Vec<StrategyKind>>,
        mnemonic: &str,
    ) -> &'a [StrategyKind] {
        map.get(mnemonic)
            .or_else(|| map.get(""))
            .map(std::vec::Vec::as_slice)
            .unwrap_or(&[])
    }

    /// The first local-branch strategy able to run `spawn`, or `None` (`getLocalStrategy`).
    pub fn dynamic_can_exec_local(&self, spawn: &Spawn) -> Option<StrategyKind> {
        // `ExecutionPolicy.canRunLocally`: `Spawns.mayBeExecutedLocally`.
        // A spawn that also cannot run remotely (`no-remote`) has nowhere else to go, so `no-local`
        // alone is what excludes the local branch.
        if spawn.execution_info.contains_key("no-local")
            && zel_remote::spawn_runner::may_be_executed_remotely(spawn)
        {
            return None;
        }
        Self::dynamic_list(&self.dynamic_local, &spawn.mnemonic)
            .iter()
            .copied()
            .find(|k| self.can_exec(*k, spawn))
    }

    /// The first remote-branch strategy able to run `spawn`, or `None` (`getRemoteStrategy`).
    pub fn dynamic_can_exec_remote(&self, spawn: &Spawn) -> Option<StrategyKind> {
        // `ExecutionPolicy.canRunRemotely`: `Spawns.mayBeExecutedRemotely`.
        if !zel_remote::spawn_runner::may_be_executed_remotely(spawn) {
            return None;
        }
        Self::dynamic_list(&self.dynamic_remote, &spawn.mnemonic)
            .iter()
            .copied()
            .find(|k| self.can_exec(*k, spawn))
    }

    /// The strategy `--remote_local_fallback_strategy` selects for remote execution fallbacks.
    pub fn remote_local_fallback(&self) -> StrategyKind {
        self.remote_local_fallback
    }

    /// `getStrategies(resourceOwner, mnemonic)`: also returns the progress line Bazel emits when
    /// a description filter matched (`"<description> with context [ids]"`).
    /// `TestRunner` spawns and actions with no explicit progress message (`description == None`)
    /// are exempt from `--strategy_regexp` matching (`SpawnStrategyRegistry.getStrategies`).
    pub fn get_strategies_opt(
        &self,
        mnemonic: &str,
        description: Option<&str>,
    ) -> (Vec<StrategyKind>, Option<String>) {
        if mnemonic != "TestRunner" {
            if let Some(description) = description {
                for (f, ks, ids) in &self.regex_filters {
                    if f.is_included(description) {
                        let progress = format!("{description} with context [{}]", ids.join(", "));
                        // The mnemonic policy is applied to the identifiers at query time.
                        let sanitized = self.policy.mnemonic_policy.apply(mnemonic, ids);
                        let ks: Vec<StrategyKind> = if sanitized.len() == ids.len() {
                            ks.clone()
                        } else {
                            sanitized
                                .iter()
                                .filter(|i| !i.is_empty())
                                .filter_map(|i| Self::lookup(&self.identifier_to_kind, i))
                                .collect()
                        };
                        if !ks.is_empty() {
                            return (ks, Some(progress));
                        }
                        // Matched but resolved to no strategies: Bazel falls through (empty list).
                        return self.after_regex(mnemonic, Some(progress));
                    }
                }
            }
        }
        self.after_regex(mnemonic, None)
    }

    pub fn get_strategies(
        &self,
        mnemonic: &str,
        description: &str,
    ) -> (Vec<StrategyKind>, Option<String>) {
        self.get_strategies_opt(mnemonic, (!description.is_empty()).then_some(description))
    }

    fn after_regex(
        &self,
        mnemonic: &str,
        progress: Option<String>,
    ) -> (Vec<StrategyKind>, Option<String>) {
        if let Some(ks) = self.mnemonic_to_strategies.get(mnemonic) {
            return (ks.clone(), progress);
        }
        (self.default_strategies.clone(), progress)
    }

    pub fn default_strategies(&self) -> &[StrategyKind] {
        &self.default_strategies
    }

    pub fn registered_identifiers(&self) -> Vec<String> {
        let keys: Vec<String> = self
            .identifier_to_kind
            .iter()
            .map(|(i, _)| i.clone())
            .collect();
        java_hashmap_order(&keys)
    }

    /// `SpawnStrategyResolver.resolve`: the strategies able to execute `spawn`, in priority
    /// order, or Bazel's `NO_USABLE_STRATEGY_FOUND` message.
    pub fn resolve_opt(
        &self,
        spawn: &Spawn,
        description: Option<&str>,
    ) -> Result<(Vec<StrategyKind>, Option<String>), String> {
        let (strategies, progress) = self.get_strategies_opt(&spawn.mnemonic, description);
        // `StrategyPlatformFilter.getStrategies`: keep only what the exec platform allows.
        let platform =
            normalize_platform_label(spawn.execution_platform.as_deref().unwrap_or(HOST_PLATFORM));
        let strategies: Vec<StrategyKind> = match self.platform_filters.get(&platform) {
            Some(allowed) => strategies
                .into_iter()
                .filter(|s| allowed.contains(s))
                .collect(),
            None => strategies,
        };
        let execable: Vec<StrategyKind> = strategies
            .iter()
            .copied()
            .filter(|s| self.can_exec(*s, spawn))
            .collect();
        if execable.is_empty() {
            let path_mapping_clause = if spawn.uses_path_mapping() {
                ", which requires sandboxing due to path mapping,"
            } else {
                ""
            };
            return Err(format!(
                "{} spawn{} cannot be executed with any of the available strategies: [{}]. Your --spawn_strategy, --genrule_strategy, --strategy and/or --allowed_strategies_by_exec_platform flags are probably too strict. Visit https://github.com/bazelbuild/bazel/issues/7480 for advice.",
                spawn.mnemonic,
                path_mapping_clause,
                strategies.iter().map(|s| s.name()).collect::<Vec<_>>().join(", ")
            ));
        }
        Ok((execable, progress))
    }

    pub fn resolve(
        &self,
        spawn: &Spawn,
        description: &str,
    ) -> Result<(Vec<StrategyKind>, Option<String>), String> {
        self.resolve_opt(spawn, (!description.is_empty()).then_some(description))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn av() -> StrategyAvailability {
        StrategyAvailability {
            process_wrapper_sandbox: true,
            darwin_sandbox: true,
            target_os: "macos",
            ..Default::default()
        }
    }

    fn sp(mnemonic: &str) -> Spawn {
        Spawn {
            mnemonic: mnemonic.into(),
            ..Default::default()
        }
    }

    fn reg(opts: StrategyOptions) -> SpawnStrategyRegistry {
        SpawnStrategyRegistry::build(&opts, &av()).unwrap()
    }

    #[test]
    fn default_order_is_worker_sandboxed_local() {
        let r = reg(StrategyOptions::default());
        assert_eq!(
            r.default_strategies(),
            [
                StrategyKind::Worker,
                StrategyKind::DarwinSandbox,
                StrategyKind::Standalone
            ]
        );
        // A plain spawn can't use the worker; it goes to the (darwin) sandbox.
        let (k, _) = r.resolve(&sp("CppCompile"), "Compiling a.cc").unwrap();
        assert_eq!(k, [StrategyKind::DarwinSandbox, StrategyKind::Standalone]);
        // A worker-capable spawn prefers the worker (when it has tools).
        let mut s = sp("Javac");
        s.execution_info
            .insert("supports-workers".into(), "1".into());
        s.tool_inputs
            .push(zel_vfs::PathFragment::create("tools/javac"));
        assert_eq!(r.resolve(&s, "x").unwrap().0[0], StrategyKind::Worker);
        // Without tools, worker is skipped and it falls through to sandboxed.
        let mut s_no_tools = sp("Javac");
        s_no_tools
            .execution_info
            .insert("supports-workers".into(), "1".into());
        assert_eq!(
            r.resolve(&s_no_tools, "x").unwrap().0[0],
            StrategyKind::DarwinSandbox
        );
        // `local` execution requirement skips the sandbox.
        let mut s = sp("Genrule");
        s.execution_info.insert("local".into(), "1".into());
        assert_eq!(r.resolve(&s, "x").unwrap().0, [StrategyKind::Standalone]);
    }

    #[test]
    fn sandboxed_alias_follows_registration_order_without_darwin() {
        let a = StrategyAvailability {
            process_wrapper_sandbox: true,
            target_os: "linux",
            ..Default::default()
        };
        let r = SpawnStrategyRegistry::build(&StrategyOptions::default(), &a).unwrap();
        assert_eq!(
            r.default_strategies()[1],
            StrategyKind::ProcessWrapperSandbox
        );
        let a = StrategyAvailability::default();
        let r = SpawnStrategyRegistry::build(
            &StrategyOptions {
                spawn_strategy: vec!["local".into()],
                ..Default::default()
            },
            &a,
        )
        .unwrap();
        assert_eq!(r.default_strategies(), [StrategyKind::Standalone]);
        let e = SpawnStrategyRegistry::build(
            &StrategyOptions {
                spawn_strategy: vec!["sandboxed".into()],
                ..Default::default()
            },
            &a,
        )
        .unwrap_err();
        assert!(e.starts_with("'sandboxed' was requested for explicit default strategies but no strategy with that identifier was registered. Valid values are: ["), "{e}");
    }

    #[test]
    fn mnemonic_beats_default_and_genrule_strategy_is_overridable() {
        let o = StrategyOptions::from_raw(
            &["sandboxed".into()],
            &["local".into()],
            &[
                "Javac=worker,local".into(),
                "CppCompile=standalone".into(),
                "Javac=sandboxed".into(),
            ],
            &[],
        )
        .unwrap();
        let r = reg(o);
        assert_eq!(
            r.get_strategies("Genrule", "").0,
            [StrategyKind::Standalone]
        );
        assert_eq!(
            r.get_strategies("Javac", "").0,
            [StrategyKind::DarwinSandbox],
            "last wins"
        );
        assert_eq!(
            r.get_strategies("CppCompile", "").0,
            [StrategyKind::Standalone]
        );
        assert_eq!(
            r.get_strategies("Other", "").0,
            [StrategyKind::DarwinSandbox]
        );
        // --strategy=Genrule=... overrides --genrule_strategy.
        let o =
            StrategyOptions::from_raw(&[], &["local".into()], &["Genrule=sandboxed".into()], &[])
                .unwrap();
        assert_eq!(
            reg(o).get_strategies("Genrule", "").0,
            [StrategyKind::DarwinSandbox]
        );
    }

    #[test]
    fn strategy_regexp_has_priority_and_last_wins() {
        let o = StrategyOptions::from_raw(
            &["sandboxed".into()],
            &[],
            &["Foo=standalone".into()],
            &[
                "Compiling.*/bar=local".into(),
                "Compiling=sandboxed".into(),
                "//excl,-//excl/skip=local".into(),
            ],
        )
        .unwrap();
        let r = reg(o);
        let (k, progress) = r.get_strategies("Foo", "Compiling //foo/bar/baz");
        assert_eq!(
            k,
            [StrategyKind::DarwinSandbox],
            "later --strategy_regexp wins over earlier"
        );
        assert_eq!(
            progress.unwrap(),
            "Compiling //foo/bar/baz with context [sandboxed]"
        );
        assert_eq!(
            r.get_strategies("Foo", "Linking x").0,
            [StrategyKind::Standalone],
            "falls to mnemonic"
        );
        assert_eq!(
            r.get_strategies("Foo", "Building //excl/pkg").0,
            [StrategyKind::Standalone]
        );
        assert_eq!(
            r.get_strategies("Bar", "Building //excl/pkg").0,
            [StrategyKind::Standalone]
        );
        assert_eq!(
            r.get_strategies("Bar", "Building //excl/skip").0,
            [StrategyKind::DarwinSandbox]
        );
        // Identical filter twice: last identifiers win.
        let o = StrategyOptions::from_raw(&[], &[], &[], &["x=local".into(), "x=sandboxed".into()])
            .unwrap();
        assert_eq!(
            reg(o).get_strategies("M", "x").0,
            [StrategyKind::DarwinSandbox]
        );
    }

    #[test]
    fn regex_filter_semantics() {
        let f = RegexFilter::convert("//foo.*\\.cc,-//foo/bar").unwrap();
        assert!(f.is_included("Compiling //foo/x.cc"));
        assert!(!f.is_included("Compiling //foo/bar/x.cc"));
        assert!(!f.is_included("other"));
        assert!(RegexFilter::convert("-only/exclude")
            .unwrap()
            .is_included("anything else"));
        assert!(RegexFilter::convert("a\\,b").unwrap().is_included("xa,by"));
        assert!(RegexFilter::convert("--x")
            .unwrap_err()
            .starts_with("Failed to build filter: value looks like another flag (--x)"));
        assert!(RegexFilter::convert("(")
            .unwrap_err()
            .starts_with("Failed to build valid regular expression"));
        assert!(RegexFilter::convert("^Comp")
            .unwrap()
            .is_included("Compiling"));
        assert!(!RegexFilter::convert("^Comp")
            .unwrap()
            .is_included("xCompiling"));
    }

    #[test]
    fn unknown_strategy_error_mentions_request_and_valid_values() {
        let e = SpawnStrategyRegistry::build(
            &StrategyOptions::from_raw(&[], &[], &["Javac=bogus".into()], &[]).unwrap(),
            &av(),
        )
        .unwrap_err();
        assert!(e.starts_with("'bogus' was requested for mnemonic Javac but no strategy with that identifier was registered. Valid values are: ["));
        for id in [
            "worker",
            "standalone",
            "local",
            "sandboxed",
            "processwrapper-sandbox",
            "darwin-sandbox",
        ] {
            assert!(e.contains(id), "{e}");
        }
        assert!(!e.contains("remote"));
        let e = SpawnStrategyRegistry::build(
            &StrategyOptions::from_raw(&[], &[], &[], &["x=nope".into()]).unwrap(),
            &av(),
        )
        .unwrap_err();
        assert!(e.contains("was requested for filter x but"));
        let e = SpawnStrategyRegistry::build(
            &StrategyOptions::from_raw(&["remote".into()], &[], &[], &[]).unwrap(),
            &av(),
        )
        .unwrap_err();
        assert!(e.contains("'remote' was requested"));
        let parsed = StrategyOptions::from_raw(&[], &[], &["noequals".into()], &[]).unwrap();
        assert_eq!(
            parsed.strategy,
            vec![(String::new(), vec!["noequals".into()])]
        );
    }

    #[test]
    fn allowed_strategies_by_exec_platform_filters_candidates() {
        let r = reg(StrategyOptions {
            spawn_strategy: vec!["sandboxed".into(), "local".into()],
            allowed_by_exec_platform: vec![("@platforms//host:host".into(), vec!["local".into()])],
            ..Default::default()
        });
        let (k, _) = r.resolve(&sp("CppCompile"), "x").unwrap();
        assert_eq!(k, [StrategyKind::Standalone]);
        let mut other = sp("CppCompile");
        other.execution_platform = Some("//:linux".into());
        assert_eq!(r.resolve(&other, "x").unwrap().0.len(), 2);
        let r = reg(StrategyOptions {
            spawn_strategy: vec!["local".into()],
            allowed_by_exec_platform: vec![(
                "@@platforms//host:host".into(),
                vec!["worker".into()],
            )],
            ..Default::default()
        });
        assert!(r
            .resolve(&sp("CppCompile"), "x")
            .unwrap_err()
            .contains("cannot be executed with any of the available strategies: []"));
    }

    fn mp(default: &[&str], per: &[(&str, &[&str])]) -> zel_options::MnemonicPolicy {
        zel_options::MnemonicPolicy {
            default_allowlist: default
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            strategy_allowlist: per
                .iter()
                .map(|(m, ss)| zel_options::StrategiesForMnemonic {
                    mnemonic: m.to_string(),
                    strategies: ss.iter().map(std::string::ToString::to_string).collect(),
                })
                .collect(),
        }
    }

    #[test]
    fn mnemonic_policy_filters_default_and_per_mnemonic_strategies() {
        let r = reg(StrategyOptions {
            strategy: vec![("CppCompile".into(), vec!["local".into(), "worker".into()])],
            policy: StrategyPolicy {
                mnemonic_policy: mp(&["local"], &[("CppCompile", &["worker"])]),
                ..Default::default()
            },
            ..Default::default()
        });
        // Default list `worker, sandboxed, local` keeps only the default allowlist.
        assert_eq!(r.default_strategies(), [StrategyKind::Standalone]);
        let (ks, _) = r.get_strategies("CppCompile", "");
        assert_eq!(ks, vec![StrategyKind::Worker]);
        // A disallowed unknown identifier is dropped silently instead of being reported.
        let r = reg(StrategyOptions {
            strategy: vec![("X".into(), vec!["bogus".into()])],
            policy: StrategyPolicy {
                mnemonic_policy: mp(&["local"], &[]),
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(r.get_strategies("X", "").0, r.default_strategies());
    }

    #[test]
    fn regexp_filter_strategies_are_filtered_by_policy_at_query_time() {
        let r = reg(StrategyOptions {
            strategy_regexp: vec![("foo".into(), vec!["worker".into(), "local".into()])],
            policy: StrategyPolicy {
                mnemonic_policy: mp(&["local"], &[]),
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(
            r.get_strategies("Genrule", "foo bar").0,
            vec![StrategyKind::Standalone]
        );
    }

    #[test]
    fn dynamic_policies_filter_branch_strategies() {
        let mut a = av();
        a.dynamic = true;
        a.remote = true;
        let r = SpawnStrategyRegistry::build(
            &StrategyOptions {
                dynamic_local: vec![(String::new(), vec!["worker".into(), "local".into()])],
                policy: StrategyPolicy {
                    dynamic_local_policy: mp(&["local"], &[]),
                    ..Default::default()
                },
                ..Default::default()
            },
            &a,
        )
        .unwrap();
        assert_eq!(r.dynamic_local[""], vec![StrategyKind::Standalone]);
    }

    #[test]
    fn remote_local_fallback_validation() {
        let build = |fb: &str| {
            let mut a = av();
            a.dynamic = true;
            a.remote = true;
            SpawnStrategyRegistry::build(
                &StrategyOptions {
                    remote_local_fallback_strategy: fb.into(),
                    ..Default::default()
                },
                &a,
            )
        };
        assert_eq!(
            build("local").unwrap().remote_local_fallback(),
            StrategyKind::Standalone
        );
        assert!(build("")
            .unwrap_err()
            .starts_with("'' was requested for remote fallback strategy"));
        assert_eq!(
            build("dynamic").unwrap_err(),
            "'DynamicSpawnStrategy' was requested for the remote fallback strategy but is not an abstract spawn strategy (which is required for remote fallback execution)."
        );
    }

    #[test]
    fn no_local_and_no_remote_runs_locally() {
        let mut a = av();
        a.dynamic = true;
        a.remote = true;
        let r = SpawnStrategyRegistry::build(&StrategyOptions::default(), &a).unwrap();
        let mut spawn = sp("CppCompile");
        spawn
            .execution_info
            .insert("no-local".into(), String::new());
        assert!(r.dynamic_can_exec_local(&spawn).is_none());
        spawn
            .execution_info
            .insert("no-remote".into(), String::new());
        assert!(r.dynamic_can_exec_local(&spawn).is_some());
    }

    #[test]
    fn no_usable_strategy_error_matches_resolver() {
        let r = reg(StrategyOptions {
            spawn_strategy: vec!["worker".into()],
            ..Default::default()
        });
        let e = r.resolve(&sp("Genrule"), "x").unwrap_err();
        assert_eq!(
            e,
            "Genrule spawn cannot be executed with any of the available strategies: [worker]. Your --spawn_strategy, --genrule_strategy, --strategy and/or --allowed_strategies_by_exec_platform flags are probably too strict. Visit https://github.com/bazelbuild/bazel/issues/7480 for advice."
        );
    }

    #[test]
    fn java_hashmap_order_emulation() {
        // Known Java iteration order for these keys (hash & 15): "local"=..., verified by formula.
        let keys: Vec<String> = ["worker", "standalone", "local", "sandboxed"]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        let o = java_hashmap_order(&keys);
        assert_eq!(o.len(), 4);
        assert_eq!(java_hash("a"), 97);
        assert_eq!(java_hash("local"), 103_145_323);
    }

    #[test]
    fn dynamic_registered_only_when_scheduler_enabled() {
        let mut a = av();
        let o = StrategyOptions {
            spawn_strategy: vec!["dynamic".into()],
            ..Default::default()
        };
        assert!(SpawnStrategyRegistry::build(&o, &a).is_err());
        a.dynamic = true;
        a.remote = true; // `remote` is always registered by RemoteModule (dynamic's default remote branch)
        let r = SpawnStrategyRegistry::build(&o, &a).unwrap();
        assert_eq!(r.default_strategies(), [StrategyKind::Dynamic]);
    }

    #[test]
    fn path_mapping_disables_standalone_and_adds_resolver_clause() {
        let a = StrategyAvailability::default();
        let r = SpawnStrategyRegistry::build(
            &StrategyOptions {
                spawn_strategy: vec!["local".into()],
                ..Default::default()
            },
            &a,
        )
        .unwrap();
        let mut s = sp("Javac");
        s.path_mapper = zel_sandbox::PathMapper::Prefix {
            from: zel_vfs::PathFragment::create("a"),
            to: zel_vfs::PathFragment::create("b"),
        };
        let err = r.resolve(&s, "x").unwrap_err();
        assert!(
            err.contains("Javac spawn, which requires sandboxing due to path mapping, cannot be executed with any of the available strategies: [standalone]."),
            "{err}"
        );
    }

    #[test]
    fn worker_allowlist_and_docker_windows_registration() {
        let a = StrategyAvailability {
            process_wrapper_sandbox: true,
            docker: true,
            linux_sandbox: true,
            worker_allowlist: vec!["Javac".into()],
            target_os: "linux",
            ..Default::default()
        };
        let r = SpawnStrategyRegistry::build(&StrategyOptions::default(), &a).unwrap();
        assert_eq!(
            r.default_strategies(),
            [
                StrategyKind::Worker,
                StrategyKind::LinuxSandbox,
                StrategyKind::Standalone
            ]
        );
        // Docker is registered as `docker` (and does not override `sandboxed`).
        let r_doc = SpawnStrategyRegistry::build(
            &StrategyOptions {
                spawn_strategy: vec!["docker".into()],
                ..Default::default()
            },
            &a,
        )
        .unwrap();
        assert_eq!(r_doc.default_strategies(), [StrategyKind::Docker]);

        // Allowlist filters out mnemonics not listed.
        let mut s = sp("OtherTool");
        s.execution_info
            .insert("supports-workers".into(), "1".into());
        s.tool_inputs
            .push(zel_vfs::PathFragment::create("tools/other"));
        assert!(!r.can_exec(StrategyKind::Worker, &s));

        // Windows omits `sandboxed` from default list even when windows-sandbox is registered.
        let aw = StrategyAvailability {
            windows_sandbox: true,
            target_os: "windows",
            ..Default::default()
        };
        let rw = SpawnStrategyRegistry::build(&StrategyOptions::default(), &aw).unwrap();
        assert_eq!(
            rw.default_strategies(),
            [StrategyKind::Worker, StrategyKind::Standalone]
        );
    }
}
