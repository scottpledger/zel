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

//! Linux cgroup v1/v2 resource isolation for sandboxed spawns.
//! Mirrors `com.google.devtools.build.lib.sandbox.cgroups` (`VirtualCgroup`, `Mount`, `Hierarchy`,
//! `VirtualCgroupFactory` and the `controller.v1` / `controller.v2` memory and cpu controllers).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// A mounted cgroup pseudo-filesystem entry of `/proc/self/mounts` (`Mount`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub path: PathBuf,
    /// `cgroup` (v1) or `cgroup2`.
    pub fstype: String,
    /// Mount options; for v1 these name the mounted controllers.
    pub opts: Vec<String>,
}

impl Mount {
    pub fn is_v2(&self) -> bool {
        self.fstype == "cgroup2"
    }

    /// `Mount.parse`: `^[^\s#]\S*\s+(?<file>\S*)\s+(?<vfstype>cgroup2?)\s+(?<mntops>\S*).*`.
    pub fn parse(text: &str) -> Vec<Mount> {
        let mut mounts = Vec::new();
        for line in text.lines() {
            let mut chars = line.chars();
            match chars.next() {
                Some(c) if !c.is_whitespace() && c != '#' => {}
                _ => continue,
            }
            // `[^\s#]\S*\s+file\s+vfstype\s+mntops`: whitespace-separated fields.
            let mut fields = line.split_whitespace();
            let (Some(_device), Some(file), Some(vfstype), Some(mntops)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if vfstype != "cgroup" && vfstype != "cgroup2" {
                continue;
            }
            mounts.push(Mount {
                path: PathBuf::from(file),
                fstype: vfstype.to_string(),
                opts: mntops.split(',').map(str::to_string).collect(),
            });
        }
        mounts
    }
}

/// A cgroup hierarchy of the process from `/proc/self/cgroup` (`Hierarchy`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hierarchy {
    pub id: i32,
    pub controllers: Vec<String>,
    pub path: PathBuf,
}

impl Hierarchy {
    pub fn is_v2(&self) -> bool {
        self.controllers.len() == 1 && self.controllers[0].is_empty() && self.id == 0
    }

    /// `Hierarchy.parse`: `^(?<id>\d+):(?<controllers>[^:]*):(?<file>.+)`.
    pub fn parse(text: &str) -> Vec<Hierarchy> {
        let mut out = Vec::new();
        for line in text.lines() {
            let mut parts = line.splitn(3, ':');
            let (Some(id), Some(controllers), Some(file)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) || file.is_empty() {
                continue;
            }
            let Ok(id) = id.parse::<i32>() else { continue };
            out.push(Hierarchy {
                id,
                controllers: controllers.split(',').map(str::to_string).collect(),
                path: PathBuf::from(file),
            });
        }
        out
    }
}

fn read_trimmed_i64(path: &Path) -> io::Result<i64> {
    fs::read_to_string(path)?
        .trim()
        .parse::<i64>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn read_trimmed_u64_or_max(path: &Path) -> io::Result<i64> {
    let s = fs::read_to_string(path)?;
    let s = s.trim();
    // `memory.max` reads `max` when unlimited; Java's `Long.parseLong` would throw there.
    s.parse::<i64>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// The cgroup version a controller lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Version {
    /// `LegacyController` (cgroup v1).
    Legacy,
    /// `UnifiedController` (cgroup v2).
    Unified,
}

/// `LegacyController.getChild` / `UnifiedController.getChild`: creates the child directory,
/// first enabling the available controllers for children on cgroup v2.
fn get_child(version: Version, path: &Path, name: &str) -> io::Result<PathBuf> {
    if version == Version::Unified {
        let subtree = path.join("cgroup.subtree_control");
        let controllers = path.join("cgroup.controllers");
        if is_writable(&subtree) && is_readable(&controllers) {
            let text = fs::read_to_string(&controllers)?;
            // Guava's `CharSink.writeLines(lines, " ")` terminates every line with the separator.
            let mut out = String::new();
            for c in text.split_whitespace() {
                out.push('+');
                out.push_str(c);
                out.push(' ');
            }
            fs::write(&subtree, out)?;
        }
    }
    let child = path.join(name);
    // `File.mkdirs()` ignores failures; callers check `exists()` afterwards.
    let _ = fs::create_dir_all(&child);
    Ok(child)
}

fn is_writable(p: &Path) -> bool {
    fs::OpenOptions::new().write(true).open(p).is_ok()
}

fn is_readable(p: &Path) -> bool {
    fs::File::open(p).is_ok()
}

/// `File.canWrite()` on a directory.
#[cfg(unix)]
fn dir_writable(p: &Path) -> bool {
    extern "C" {
        fn access(
            path: *const std::os::raw::c_char,
            mode: std::os::raw::c_int,
        ) -> std::os::raw::c_int;
    }
    const W_OK: std::os::raw::c_int = 2;
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: `access` only reads the NUL-terminated path.
    unsafe { access(c.as_ptr(), W_OK) == 0 }
}

#[cfg(not(unix))]
fn dir_writable(_p: &Path) -> bool {
    false
}

/// A cgroup memory controller (`Controller.Memory`).
#[derive(Debug, Clone)]
pub struct MemoryController {
    path: PathBuf,
    version: Version,
}

impl MemoryController {
    pub fn legacy(path: PathBuf) -> Self {
        Self {
            path,
            version: Version::Legacy,
        }
    }

    pub fn unified(path: PathBuf) -> Self {
        Self {
            path,
            version: Version::Unified,
        }
    }

    pub fn is_legacy(&self) -> bool {
        self.version == Version::Legacy
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.path.is_dir()
    }

    pub fn child(&self, name: &str) -> io::Result<Self> {
        Ok(Self {
            path: get_child(self.version, &self.path, name)?,
            version: self.version,
        })
    }

    pub fn set_max_bytes(&self, bytes: i64) -> io::Result<()> {
        match self.version {
            Version::Legacy => {
                fs::write(self.path.join("memory.limit_in_bytes"), bytes.to_string())
            }
            Version::Unified => {
                fs::write(self.path.join("memory.max"), bytes.to_string())?;
                // Set swap to 0 so that it doesn't unexpectedly consume more than the memory
                // limit when swap is enabled.
                fs::write(self.path.join("memory.swap.max"), "0")
            }
        }
    }

    pub fn max_bytes(&self) -> io::Result<i64> {
        match self.version {
            Version::Legacy => read_trimmed_i64(&self.path.join("memory.limit_in_bytes")),
            Version::Unified => read_trimmed_u64_or_max(&self.path.join("memory.max")),
        }
    }

    pub fn usage_in_bytes(&self) -> io::Result<i64> {
        match self.version {
            Version::Legacy => read_trimmed_i64(&self.path.join("memory.usage_in_bytes")),
            Version::Unified => read_trimmed_i64(&self.path.join("memory.current")),
        }
    }
}

/// A cgroup cpu controller (`Controller.Cpu`).
#[derive(Debug, Clone)]
pub struct CpuController {
    path: PathBuf,
    version: Version,
}

impl CpuController {
    pub fn legacy(path: PathBuf) -> Self {
        Self {
            path,
            version: Version::Legacy,
        }
    }

    pub fn unified(path: PathBuf) -> Self {
        Self {
            path,
            version: Version::Unified,
        }
    }

    pub fn is_legacy(&self) -> bool {
        self.version == Version::Legacy
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.path.is_dir()
    }

    pub fn child(&self, name: &str) -> io::Result<Self> {
        Ok(Self {
            path: get_child(self.version, &self.path, name)?,
            version: self.version,
        })
    }

    pub fn set_cpus(&self, cpus: f64) -> io::Result<()> {
        match self.version {
            Version::Legacy => {
                let period = read_trimmed_i64(&self.path.join("cpu.cfs_period_us"))?;
                let quota = java_round(cpus * period as f64);
                fs::write(self.path.join("cpu.cfs_quota_us"), quota.to_string())
            }
            Version::Unified => {
                let text = fs::read_to_string(self.path.join("cpu.max"))?;
                // `scanner.skip("\\S+\\s").nextInt()`: "<quota|max> <period>".
                let period: i64 = text
                    .split_whitespace()
                    .nth(1)
                    .and_then(|p| p.parse().ok())
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "malformed cpu.max")
                    })?;
                let quota = java_round(period as f64 * cpus);
                fs::write(self.path.join("cpu.max"), format!("{quota} {period}"))
            }
        }
    }

    pub fn cpus(&self) -> io::Result<i64> {
        match self.version {
            Version::Legacy => {
                let quota = read_trimmed_i64(&self.path.join("cpu.cfs_quota_us"))?;
                let period = read_trimmed_i64(&self.path.join("cpu.cfs_period_us"))?;
                Ok(quota / period)
            }
            Version::Unified => {
                let text = fs::read_to_string(self.path.join("cpu.max"))?;
                let mut it = text.split_whitespace();
                match it.next().and_then(|q| q.parse::<i64>().ok()) {
                    // Not a number: assume no limit and all processors available.
                    None => Ok(std::thread::available_parallelism()
                        .map(|n| n.get() as i64)
                        .unwrap_or(1)),
                    Some(quota) => {
                        let period: i64 =
                            it.next().and_then(|p| p.parse().ok()).ok_or_else(|| {
                                io::Error::new(io::ErrorKind::InvalidData, "malformed cpu.max")
                            })?;
                        Ok(quota / period)
                    }
                }
            }
        }
    }
}

/// `Math.round`: round half up.
fn java_round(v: f64) -> i64 {
    (v + 0.5).floor() as i64
}

/// A virtual cgroup for the Bazel process: its memory and cpu controllers may belong to different
/// real cgroups (`VirtualCgroup`). The `NULL` cgroup has no controllers and no paths.
#[derive(Debug, Default)]
pub struct VirtualCgroup {
    cpu: Option<CpuController>,
    memory: Option<MemoryController>,
    paths: Vec<PathBuf>,
    children: Mutex<Vec<Arc<VirtualCgroup>>>,
}

impl VirtualCgroup {
    /// `VirtualCgroup.NULL`.
    pub fn null() -> Arc<VirtualCgroup> {
        Arc::new(VirtualCgroup::default())
    }

    pub fn cpu(&self) -> Option<&CpuController> {
        self.cpu.as_ref()
    }

    pub fn memory(&self) -> Option<&MemoryController> {
        self.memory.as_ref()
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// `VirtualCgroup.createRoot(procMounts, procCgroup)`.
    pub fn create_root_from(proc_mounts: &Path, proc_cgroup: &Path) -> io::Result<VirtualCgroup> {
        let mounts = Mount::parse(&fs::read_to_string(proc_mounts)?);
        let hierarchies = Hierarchy::parse(&fs::read_to_string(proc_cgroup)?);
        Self::create_root(&mounts, &hierarchies)
    }

    /// `VirtualCgroup.createRoot(mounts, hierarchies)`.
    pub fn create_root(mounts: &[Mount], hierarchies: &[Hierarchy]) -> io::Result<VirtualCgroup> {
        // controller -> hierarchy; for cgroup v2 the only "controller" is the empty string. For v1
        // several mount points of the same controller are views of one hierarchy, so keeping the
        // last one is fine (`ImmutableMap.toImmutableMap` would reject duplicates; the kernel
        // does not report the same controller in two hierarchies).
        let mut by_controller: HashMap<&str, &Hierarchy> = HashMap::new();
        for h in hierarchies {
            for c in &h.controllers {
                by_controller.insert(c.as_str(), h);
            }
        }
        let mut memory: Option<MemoryController> = None;
        let mut cpu: Option<CpuController> = None;
        let mut paths: Vec<PathBuf> = Vec::new();
        let add_path = |p: PathBuf, paths: &mut Vec<PathBuf>| {
            if !paths.contains(&p) {
                paths.push(p);
            }
        };

        for m in mounts {
            if memory.is_some() && cpu.is_some() {
                break;
            }
            if m.is_v2() {
                let Some(h) = by_controller.get("") else {
                    continue;
                };
                let rel = h.path.strip_prefix("/").unwrap_or(&h.path);
                let mut cgroup = m.path.join(rel);
                if cgroup != m.path {
                    // Because of the "no internal processes" rule, it is not possible to create
                    // non-empty child cgroups on non-root cgroups with member processes. Instead
                    // go up one level in the hierarchy and declare a sibling.
                    if let Some(parent) = cgroup.parent() {
                        cgroup = parent.to_path_buf();
                    }
                }
                if !dir_writable(&cgroup) {
                    continue;
                }
                add_path(cgroup.clone(), &mut paths);
                let controllers = fs::read_to_string(cgroup.join("cgroup.controllers"))?;
                for c in controllers.split_whitespace() {
                    match c {
                        "memory" if memory.is_none() => {
                            memory = Some(MemoryController::unified(cgroup.clone()));
                        }
                        "cpu" if cpu.is_none() => {
                            cpu = Some(CpuController::unified(cgroup.clone()));
                        }
                        _ => {}
                    }
                }
            } else {
                for opt in &m.opts {
                    let Some(h) = by_controller.get(opt.as_str()) else {
                        continue;
                    };
                    let rel = h.path.strip_prefix("/").unwrap_or(&h.path);
                    let cgroup = m.path.join(rel);
                    if !dir_writable(&cgroup) {
                        continue;
                    }
                    add_path(cgroup.clone(), &mut paths);
                    match opt.as_str() {
                        "memory" if memory.is_none() => {
                            memory = Some(MemoryController::legacy(cgroup));
                        }
                        "cpu" if cpu.is_none() => {
                            cpu = Some(CpuController::legacy(cgroup));
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(VirtualCgroup {
            cpu,
            memory,
            paths,
            children: Mutex::new(Vec::new()),
        })
    }

    /// `VirtualCgroup.createChild`.
    pub fn create_child(&self, name: &str) -> io::Result<Arc<VirtualCgroup>> {
        let mut paths: Vec<PathBuf> = Vec::new();
        let memory = match &self.memory {
            Some(m) => {
                let c = m.child(name)?;
                paths.push(c.path().to_path_buf());
                Some(c)
            }
            None => None,
        };
        let cpu = match &self.cpu {
            Some(c) => {
                let child = c.child(name)?;
                if !paths.iter().any(|p| p == child.path()) {
                    paths.push(child.path().to_path_buf());
                }
                Some(child)
            }
            None => None,
        };
        let child = Arc::new(VirtualCgroup {
            cpu,
            memory,
            paths,
            children: Mutex::new(Vec::new()),
        });
        self.children
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::clone(&child));
        Ok(child)
    }

    /// `VirtualCgroup.addProcess`.
    pub fn add_process(&self, pid: i64) -> io::Result<()> {
        for p in &self.paths {
            fs::write(p.join("cgroup.procs"), pid.to_string())?;
        }
        Ok(())
    }

    /// `VirtualCgroup.getMemoryUsageInKb`.
    pub fn memory_usage_kb(&self) -> i64 {
        match &self.memory {
            Some(m) => m.usage_in_bytes().map(|b| b / 1024).unwrap_or(0),
            None => 0,
        }
    }

    pub fn exists(&self) -> bool {
        // At least one controller, and every controller we have must have its directory, since
        // all of `paths` are handed to the process.
        (self.memory.is_some() || self.cpu.is_some())
            && self.memory.as_ref().is_none_or(MemoryController::exists)
            && self.cpu.as_ref().is_none_or(CpuController::exists)
    }

    /// `VirtualCgroup.destroy`: removes the (empty) cgroup directories, children first.
    pub fn destroy(&self) {
        let children: Vec<_> = self
            .children
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for c in children {
            c.destroy();
        }
        for p in &self.paths {
            if p.exists() {
                let _ = fs::remove_dir(p);
            }
        }
    }
}

static INSTANCE: Mutex<Option<Arc<VirtualCgroup>>> = Mutex::new(None);

/// `VirtualCgroup.getInstance`: the `blaze_<pid>_spawns.slice` cgroup that holds every spawn
/// cgroup; `NULL` off Linux or when no cgroup is usable. Unlike Bazel's memoized supplier, a
/// destroyed instance is recreated by the next call, so a later build in the same server doesn't
/// reuse a slice whose directory (and enabled controllers) is gone.
pub fn instance() -> Arc<VirtualCgroup> {
    let mut slot = INSTANCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(i) = slot.as_ref() {
        return Arc::clone(i);
    }
    let created = if !cfg!(target_os = "linux") {
        VirtualCgroup::null()
    } else {
        match VirtualCgroup::create_root_from(
            Path::new("/proc/self/mounts"),
            Path::new("/proc/self/cgroup"),
        )
        .and_then(|root| root.create_child(&format!("blaze_{}_spawns.slice", std::process::id())))
        {
            Ok(c) => c,
            Err(_) => VirtualCgroup::null(),
        }
    };
    *slot = Some(Arc::clone(&created));
    created
}

/// `VirtualCgroup.deleteInstance`: destroys the slice; the next [`instance`] creates a new one.
pub fn delete_instance() {
    let old = INSTANCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(i) = old {
        i.destroy();
    }
}

/// `VirtualCgroupFactory`: creates one child cgroup per spawn with the configured limits.
pub struct VirtualCgroupFactory {
    name: String,
    default_limits: BTreeMap<String, f64>,
    root: Arc<VirtualCgroup>,
    cgroups: Mutex<HashMap<u64, Arc<VirtualCgroup>>>,
    always_create: bool,
}

impl VirtualCgroupFactory {
    pub fn new(
        name: &str,
        root: Arc<VirtualCgroup>,
        default_limits: BTreeMap<String, f64>,
        always_create: bool,
    ) -> Self {
        Self {
            name: name.to_string(),
            default_limits,
            root,
            cgroups: Mutex::new(HashMap::new()),
            always_create,
        }
    }

    /// Creates the cgroup of spawn `id` with `limits` (cpu in cores, memory in MB), falling back to
    /// the default limits. Returns the `NULL` cgroup when nothing is limited.
    pub fn create(
        &self,
        id: u64,
        limits: &BTreeMap<String, f64>,
    ) -> io::Result<Arc<VirtualCgroup>> {
        if !self.always_create && self.default_limits.is_empty() && limits.is_empty() {
            return Ok(VirtualCgroup::null());
        }
        let get = |k: &str| {
            limits
                .get(k)
                .or_else(|| self.default_limits.get(k))
                .copied()
                .unwrap_or(0.0)
        };
        let cpu_limit = get("cpu");
        let memory_limit = (get("memory") * 1024.0 * 1024.0) as i64;
        if !self.always_create && cpu_limit == 0.0 && memory_limit == 0 {
            return Ok(VirtualCgroup::null());
        }
        let child_name = format!("{}{}.scope", self.name, id);
        let cgroup = self.root.create_child(&child_name)?;
        self.cgroups
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, Arc::clone(&cgroup));
        if memory_limit > 0 {
            if let Some(mem) = cgroup.memory() {
                mem.set_max_bytes(memory_limit)?;
                if mem.max_bytes()? != memory_limit {
                    eprintln!(
                        "WARNING: Failed to set cgroup memory limit for {child_name} to {memory_limit}"
                    );
                }
            }
        }
        if cpu_limit > 0.0 {
            if let Some(cpu) = cgroup.cpu() {
                cpu.set_cpus(cpu_limit)?;
                if cpu.cpus()? as f64 != cpu_limit {
                    eprintln!(
                        "WARNING: Failed to set cgroup cpu limit for {child_name} to {cpu_limit}"
                    );
                }
            }
        }
        Ok(cgroup)
    }

    pub fn get(&self, id: u64) -> Option<Arc<VirtualCgroup>> {
        self.cgroups
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .cloned()
    }

    /// Removes and destroys the cgroup of spawn `id`. Cgroups must not linger until the sandbox is
    /// deleted because Linux has a hard limit of 65535 memory controllers.
    pub fn remove(&self, id: u64) -> Option<Arc<VirtualCgroup>> {
        let cg = self
            .cgroups
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        if let Some(c) = &cg {
            c.destroy();
        }
        cg
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zel-cg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn parses_mounts_and_hierarchies() {
        let mounts = Mount::parse(
            "proc /proc proc rw 0 0\n\
             # comment cgroup\n\
             cgroup2 /sys/fs/cgroup cgroup2 rw,nosuid,nodev 0 0\n\
             cgroup /sys/fs/cgroup/memory cgroup rw,memory 0 0\n\
             cgroup /sys/fs/cgroup/cpu,cpuacct cgroup rw,cpu,cpuacct 0 0\n",
        );
        assert_eq!(mounts.len(), 3);
        assert!(mounts[0].is_v2());
        assert_eq!(mounts[1].opts, ["rw", "memory"]);
        assert_eq!(mounts[2].path, Path::new("/sys/fs/cgroup/cpu,cpuacct"));

        let hs = Hierarchy::parse("0::/user.slice/a.scope\n4:memory:/g\n3:cpu,cpuacct:/h\nbogus\n");
        assert_eq!(hs.len(), 3);
        assert!(hs[0].is_v2());
        assert_eq!(hs[0].path, Path::new("/user.slice/a.scope"));
        assert!(!hs[1].is_v2());
        assert_eq!(hs[2].controllers, ["cpu", "cpuacct"]);
    }

    #[test]
    fn v2_root_children_limits_and_cleanup() {
        let root = tmp("v2");
        // The process is in <mount>/a/b: a sibling is created under <mount>/a.
        let parent = root.join("a");
        fs::create_dir_all(parent.join("b")).unwrap();
        fs::write(
            parent.join("cgroup.controllers"),
            "cpuset cpu io memory pids\n",
        )
        .unwrap();
        fs::write(parent.join("cgroup.subtree_control"), "").unwrap();
        let mounts = vec![Mount {
            path: root.clone(),
            fstype: "cgroup2".into(),
            opts: vec!["rw".into()],
        }];
        let hs = vec![Hierarchy {
            id: 0,
            controllers: vec![String::new()],
            path: PathBuf::from("/a/b"),
        }];
        let vroot = VirtualCgroup::create_root(&mounts, &hs).unwrap();
        assert_eq!(vroot.paths(), std::slice::from_ref(&parent));
        assert!(vroot.cpu().is_some() && vroot.memory().is_some());

        let slice = vroot.create_child("blaze_1_spawns.slice").unwrap();
        // Subtree control enabled for the available controllers before creating the child.
        assert_eq!(
            fs::read_to_string(parent.join("cgroup.subtree_control")).unwrap(),
            "+cpuset +cpu +io +memory +pids "
        );
        let slice_dir = parent.join("blaze_1_spawns.slice");
        assert!(slice_dir.is_dir());
        fs::write(slice_dir.join("cpu.max"), "max 100000").unwrap();

        let factory = VirtualCgroupFactory::new(
            "sandbox_",
            slice,
            BTreeMap::from([("memory".to_string(), 10.0), ("cpu".to_string(), 0.0)]),
            false,
        );
        let cg = factory.create(7, &BTreeMap::new()).unwrap();
        let scope = slice_dir.join("sandbox_7.scope");
        assert_eq!(cg.paths(), std::slice::from_ref(&scope));
        assert_eq!(
            fs::read_to_string(scope.join("memory.max")).unwrap(),
            (10 * 1024 * 1024).to_string()
        );
        assert_eq!(
            fs::read_to_string(scope.join("memory.swap.max")).unwrap(),
            "0"
        );
        // A per-spawn cpu limit overrides the default (cores -> quota/period).
        // (the kernel creates `cpu.max` in new cgroups; the fake fs needs it up front)
        let scope2 = slice_dir.join("sandbox_8.scope");
        fs::create_dir_all(&scope2).unwrap();
        fs::write(scope2.join("cpu.max"), "max 100000").unwrap();
        let cg2 = factory
            .create(8, &BTreeMap::from([("cpu".to_string(), 2.0)]))
            .unwrap();
        assert_eq!(cg2.paths(), std::slice::from_ref(&scope2));
        assert_eq!(
            fs::read_to_string(scope2.join("cpu.max")).unwrap(),
            "200000 100000"
        );
        assert!(factory.get(7).is_some());
        assert!(factory.remove(7).is_some());
        assert!(factory.get(7).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn v1_controllers_and_null_factory() {
        let root = tmp("v1");
        let mem = root.join("memory/g");
        let cpu = root.join("cpu/h");
        fs::create_dir_all(&mem).unwrap();
        fs::create_dir_all(&cpu).unwrap();
        let mounts = vec![
            Mount {
                path: root.join("memory"),
                fstype: "cgroup".into(),
                opts: vec!["rw".into(), "memory".into()],
            },
            Mount {
                path: root.join("cpu"),
                fstype: "cgroup".into(),
                opts: vec!["rw".into(), "cpu".into(), "cpuacct".into()],
            },
        ];
        let hs = vec![
            Hierarchy {
                id: 4,
                controllers: vec!["memory".into()],
                path: PathBuf::from("/g"),
            },
            Hierarchy {
                id: 3,
                controllers: vec!["cpu".into(), "cpuacct".into()],
                path: PathBuf::from("/h"),
            },
        ];
        let vroot = VirtualCgroup::create_root(&mounts, &hs).unwrap();
        assert!(vroot.memory().unwrap().is_legacy());
        assert_eq!(vroot.paths().len(), 2);
        let child = vroot.create_child("c").unwrap();
        assert!(mem.join("c").is_dir() && cpu.join("c").is_dir());
        fs::write(cpu.join("c/cpu.cfs_period_us"), "100000\n").unwrap();
        child.cpu().unwrap().set_cpus(1.5).unwrap();
        assert_eq!(
            fs::read_to_string(cpu.join("c/cpu.cfs_quota_us")).unwrap(),
            "150000"
        );
        child.memory().unwrap().set_max_bytes(4096).unwrap();
        assert_eq!(child.memory().unwrap().max_bytes().unwrap(), 4096);

        // No limits configured: the factory hands out the NULL cgroup and creates nothing.
        let f = VirtualCgroupFactory::new("s_", child, BTreeMap::new(), false);
        let n = f.create(1, &BTreeMap::new()).unwrap();
        assert!(n.paths().is_empty() && n.memory().is_none());
        let f0 = VirtualCgroupFactory::new(
            "s_",
            VirtualCgroup::null(),
            BTreeMap::from([("memory".to_string(), 0.0)]),
            false,
        );
        assert!(f0.create(2, &BTreeMap::new()).unwrap().paths().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    /// Removes the test slice and kills the test process on every exit path, panics included.
    #[cfg(target_os = "linux")]
    struct RealCgroupCleanup {
        dirs: Vec<PathBuf>,
        child: Option<Arc<VirtualCgroup>>,
        sleeper: Option<std::process::Child>,
    }

    #[cfg(target_os = "linux")]
    impl Drop for RealCgroupCleanup {
        fn drop(&mut self) {
            if let Some(mut s) = self.sleeper.take() {
                let _ = s.kill();
                let _ = s.wait();
            }
            // The kernel needs a moment to drop the dead process before rmdir works.
            for _ in 0..50 {
                if let Some(c) = &self.child {
                    c.destroy();
                }
                for d in &self.dirs {
                    let _ = fs::remove_dir(d);
                }
                if !self.dirs.iter().any(|d| d.exists()) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }

    /// Exercises the real kernel hierarchy (v1, v2 or hybrid) of the test host: creates a child
    /// slice, sets a memory limit, moves a process into it, reads usage back and removes the
    /// slice. Skips itself when the host has no writable cgroup (typical for unprivileged CI).
    #[cfg(target_os = "linux")]
    #[test]
    fn real_cgroup_mount_child_limit_process_and_cleanup() {
        let Ok(root) = VirtualCgroup::create_root_from(
            Path::new("/proc/self/mounts"),
            Path::new("/proc/self/cgroup"),
        ) else {
            eprintln!("skipped: no usable cgroup hierarchy");
            return;
        };
        let name = format!("zel_cg_test_{}", std::process::id());
        // Every directory `create_child` may create, so a partial failure is cleaned up too.
        let mut cleanup = RealCgroupCleanup {
            dirs: root.paths().iter().map(|p| p.join(&name)).collect(),
            child: None,
            sleeper: None,
        };
        let Ok(child) = root.create_child(&name) else {
            eprintln!("skipped: cgroup root is not writable");
            return;
        };
        cleanup.child = Some(Arc::clone(&child));
        let Some(mem) = child.memory().filter(|m| m.exists()) else {
            eprintln!("skipped: no memory controller");
            return;
        };
        let limit = 256 * 1024 * 1024;
        match mem.set_max_bytes(limit) {
            Ok(()) => {
                // The kernel rounds the limit to whole pages, never below the request.
                let got = mem.max_bytes().unwrap();
                assert!(got >= limit && got < limit + 65536, "limit {got}");
            }
            Err(e) => eprintln!("memory limit not settable here: {e}"),
        }
        let sleeper = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = i64::from(sleeper.id());
        cleanup.sleeper = Some(sleeper);
        if child.add_process(pid).is_ok() {
            // A real read of the controller's usage file (not the 0 fallback of `memory_usage_kb`).
            let bytes = mem.usage_in_bytes().expect("usage file is readable");
            assert!(bytes >= 0, "usage {bytes}");
        }
        drop(cleanup);
        assert!(
            !root.paths().iter().any(|p| p.join(&name).exists()),
            "slice directories were not removed"
        );
    }
}
