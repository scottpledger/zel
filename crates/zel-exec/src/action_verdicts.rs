//! Check mode for skipping up-to-date actions (issue 823, step 2).
//!
//! Bazel does not evaluate an action whose Skyframe node is clean: neither its inputs nor its
//! outputs changed, so the action cache is not consulted. Zel recomputes the action key, the
//! environment digest and every input and output digest for each action in each build.
//!
//! This module records, per action, a *verdict*: the action key and environment digest it was
//! last found up to date (or last ran successfully) with, and a signature of every file system
//! entry it depends on (declared inputs, discovered inputs and outputs). It then answers whether
//! the action *could be skipped* in a later build. Nothing is skipped yet. With
//! `ZEL_ACTION_SKIP_CHECK=1` the answer is compared with the full action cache check, and the
//! action fails if the skip rule would have skipped an action that has to run. Run over the
//! parity tests and real builds, this finds gaps in the skip rule before it changes behaviour.
//! `ZEL_ACTION_SKIP_CHECK=verbose` also logs the cases where the skip rule is more cautious than
//! the full check.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, RwLock};
use std::time::{Duration, SystemTime};
use zel_vfs::{FileSystem, PathFragment};

/// An entry changed this recently could change again without its signature changing (coarse
/// timestamps), so a verdict that depends on one is never used.
#[cfg(not(test))]
const RACY_WINDOW: Duration = Duration::from_secs(2);
/// Short in tests, which wait it out.
#[cfg(test)]
pub(crate) const RACY_WINDOW: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Off,
    Check,
    Verbose,
}

fn mode() -> Mode {
    static MODE: LazyLock<Mode> = LazyLock::new(|| match std::env::var("ZEL_ACTION_SKIP_CHECK") {
        Ok(v) if v == "verbose" => Mode::Verbose,
        Ok(v) if !v.is_empty() && v != "0" => Mode::Check,
        _ => Mode::Off,
    });
    *MODE
}

#[cfg(test)]
thread_local! {
    /// Overrides [`skip_enabled`] on this thread.
    pub(crate) static TEST_SKIP: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Whether skipping is on (`ZEL_ACTION_SKIP=1`): an action whose recorded verdict still holds is
/// treated as up to date without computing any digest.
pub fn skip_enabled() -> bool {
    #[cfg(test)]
    if let Some(v) = TEST_SKIP.with(std::cell::Cell::get) {
        return v;
    }
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var("ZEL_ACTION_SKIP").is_ok_and(|v| !v.is_empty() && v != "0"));
    *ON
}

/// Whether verdicts are recorded and validated: check mode (`ZEL_ACTION_SKIP_CHECK`) or
/// skipping (`ZEL_ACTION_SKIP`).
pub fn enabled() -> bool {
    mode() != Mode::Off || skip_enabled()
}

/// What a file system entry looked like: `lstat` and `stat` (through links), so replacing a link
/// and rewriting its target both show.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sig {
    link: Option<EntrySig>,
    target: Option<EntrySig>,
    /// The sorted names in a directory: adding or removing an entry does not always show in the
    /// directory's own timestamps.
    names: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EntrySig {
    is_dir: bool,
    len: u64,
    mtime_ms: u64,
    ctime_ms: u64,
    ino: u64,
}

fn entry_sig(st: &zel_vfs::FileStatus) -> EntrySig {
    EntrySig {
        is_dir: st.is_directory,
        len: st.size,
        mtime_ms: st.last_modified_time_ms,
        ctime_ms: st.last_change_time_ms,
        ino: st.node_id,
    }
}

fn sig_of(fs: &dyn FileSystem, path: &PathFragment) -> Sig {
    // One `lstat` is enough unless the entry is a link: then the target is another look. A status
    // without a file id is not the disk's (a file system that answers for outputs known only by
    // digest does not look at the last component of the path), so it is not trusted.
    let link_status = fs.stat(path, false).ok();
    let target = match &link_status {
        Some(st) if !st.is_symlink && st.node_id != 0 => Some(st.clone()),
        _ => fs.stat(path, true).ok(),
    };
    let names = target.as_ref().filter(|t| t.is_directory).map(|_| {
        REC_LISTED.fetch_add(1, Ordering::Relaxed);
        let mut names: Vec<String> = fs
            .readdir(path)
            .map(|e| e.into_iter().map(|d| d.name).collect())
            .unwrap_or_default();
        names.sort();
        if mode() == Mode::Verbose {
            let mut m = LISTED_DIRS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let e = m.entry(path.path_string().to_string()).or_insert((0, 0));
            e.0 += 1;
            e.1 = names.len();
        }
        names
    });
    Sig {
        link: link_status.as_ref().map(entry_sig),
        target: target.as_ref().map(entry_sig),
        names,
    }
}

fn is_racy(sig: &Sig, now_ms: u64) -> bool {
    let limit = RACY_WINDOW.as_millis() as u64;
    [&sig.link, &sig.target].into_iter().flatten().any(|e| {
        now_ms.saturating_sub(e.mtime_ms) < limit || now_ms.saturating_sub(e.ctime_ms) < limit
    })
}

/// A file system entry that actions depend on, shared by every action that reads it. Its
/// `version` changes whenever a new state of the entry is recorded, so a verdict that recorded an
/// older one knows it is stale.
struct Unit {
    path: String,
    sig: Sig,
    recorded_ms: u64,
    version: u32,
    /// The entries of a directory, with the versions recorded for them.
    children: Vec<(u32, u32)>,
    /// The files of a tree artifact as `expand_tree_dir_via_fs` listed them, valid for this
    /// `version` of the directory.
    listing: Option<std::sync::Arc<Vec<String>>>,
    /// An action ran (or failed) since this entry was recorded, so what it shows may be stale.
    written: bool,
    /// The entry differs from `sig`, is too recent to trust `sig`, or was `written`.
    changed: bool,
    /// `changed`, or some entry below this directory is `tree_changed`.
    tree_changed: bool,
    /// The build that recorded this entry last.
    build: u64,
    /// The entry is a symbolic link, or has one below it: an action may change what it shows by
    /// writing somewhere else, so only `tree_changed` decides whether it is recorded again.
    aliased: bool,
    /// An action ran (or failed) since the entry was recorded and may have written it, or an entry
    /// below it. Unlike `tree_changed`, a recent modification time does not set it.
    touched: bool,
}

#[derive(Default)]
struct Table {
    ids: HashMap<String, u32>,
    units: Vec<Unit>,
    /// The entries recorded directly below each path (recorded or not), to find everything below
    /// a written output without looking at every entry.
    by_parent: HashMap<String, Vec<u32>>,
    /// The directories that hold entries somewhere below them, by their parent directory.
    subdirs: HashMap<String, Vec<String>>,
}

impl Table {
    /// Makes `dir`, and the directories above it, reachable through `subdirs`.
    fn register_dir(&mut self, dir: &str) {
        let mut chain = Vec::new();
        let mut cur = dir;
        while !self.subdirs.contains_key(cur) && !chain.contains(&cur) {
            chain.push(cur);
            match cur.rsplit_once('/') {
                Some((parent, _)) => cur = parent,
                None => break,
            }
        }
        for dir in &chain {
            self.subdirs.entry((*dir).to_string()).or_default();
        }
        for dir in &chain {
            if let Some((parent, _)) = dir.rsplit_once('/') {
                self.subdirs
                    .entry(parent.to_string())
                    .or_default()
                    .push((*dir).to_string());
            }
        }
    }
}

/// Upper bound on [`Table::units`]; past it no more verdicts are recorded.
const MAX_UNITS: usize = 8_000_000;

/// Everything recorded for one execution root. Verdicts and entries of different roots (several
/// workspaces in one process) never mix.
#[derive(Default)]
struct State {
    table: RwLock<Table>,
    verdicts: Mutex<HashMap<String, Verdict>>,
    pass_build: AtomicU64,
    pass_lock: Mutex<()>,
    /// The paths being recorded right now. A thread that needs one of them waits for the thread
    /// recording it instead of listing and reading it again, which parallel jobs reading the same
    /// sysroot directories did hundreds of times each.
    recording: Mutex<HashMap<String, Arc<Slot>>>,
    /// The paths `note_written` was called with, to tell whether an action wrote below or above an
    /// entry while it was being read. Only touched with `table` locked.
    writes: Mutex<WriteLog>,
}

/// The outputs of the actions that ran, numbered from `base`.
#[derive(Default)]
struct WriteLog {
    base: usize,
    paths: Vec<String>,
}

impl WriteLog {
    fn len(&self) -> usize {
        self.base + self.paths.len()
    }

    /// Whether something at, above or below `rel` was written since the log had `since` entries.
    fn written_since(&self, since: usize, rel: &str) -> bool {
        if since < self.base {
            return true;
        }
        self.paths[since - self.base..].iter().any(|w| {
            w == rel
                || (w.len() > rel.len() && w.starts_with(rel) && w.as_bytes()[rel.len()] == b'/')
                || (rel.len() > w.len()
                    && rel.starts_with(w.as_str())
                    && rel.as_bytes()[w.len()] == b'/')
        })
    }
}

static STATES: LazyLock<RwLock<HashMap<String, std::sync::Arc<State>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

fn state(execroot: &PathFragment) -> std::sync::Arc<State> {
    let key = execroot.path_string();
    if let Some(s) = STATES
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(key)
    {
        return std::sync::Arc::clone(s);
    }
    std::sync::Arc::clone(
        STATES
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key.to_string())
            .or_default(),
    )
}

#[derive(Clone, Debug)]
struct Verdict {
    action_key: String,
    env_digest: String,
    /// The units the action depends on and the versions it recorded.
    footprint: Vec<(u32, u32)>,
    /// Why the footprint could not be recorded (an entry that is absent from disk or cannot be
    /// tracked, and its path); never skip.
    unusable: Option<String>,
    /// Entries of the footprint that are not on disk (outputs and inputs known only remotely).
    /// They stay as they were while nothing recorded them again; whether that is good enough is
    /// for the caller to say when the action is looked at (see [`would_skip_with`]).
    absent: Vec<String>,
}

static AGREE_SKIP: AtomicU64 = AtomicU64::new(0);
static AGREE_RUN: AtomicU64 = AtomicU64::new(0);
static CAUTIOUS: AtomicU64 = AtomicU64::new(0);
static BUILD: AtomicU64 = AtomicU64::new(1);
// Entry recording since the last report (`ZEL_ACTION_SKIP_CHECK=verbose`).
static REC_NEW: AtomicU64 = AtomicU64::new(0);
static REC_AGAIN: AtomicU64 = AtomicU64::new(0);
static REC_AGAIN_TOUCHED: AtomicU64 = AtomicU64::new(0);
static REC_REUSED: AtomicU64 = AtomicU64::new(0);
static REC_LISTED: AtomicU64 = AtomicU64::new(0);
/// Microseconds, summed over threads, validating entries at the start of a build.
static VALIDATE_US: AtomicU64 = AtomicU64::new(0);
/// How often each directory was listed since the last report, and how many entries it had last
/// (`ZEL_ACTION_SKIP_CHECK=verbose`).
static LISTED_DIRS: Mutex<std::collections::BTreeMap<String, (u32, usize)>> =
    Mutex::new(std::collections::BTreeMap::new());
/// Why actions went through the full check since the last report: the reason, how often, and a
/// few examples (`ZEL_ACTION_SKIP_CHECK=verbose`).
static NOT_SKIPPED: Mutex<std::collections::BTreeMap<String, (u64, Vec<String>)>> =
    Mutex::new(std::collections::BTreeMap::new());
/// Microseconds spent, summed over threads, in `note_written` and in `finish`.
static NOTE_US: AtomicU64 = AtomicU64::new(0);
static FINISH_US: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Marks the start of a build: the next action to be checked validates every recorded entry.
pub fn new_build() {
    report_entries();
    if enabled() {
        BUILD.fetch_add(1, Ordering::AcqRel);
    }
}

/// Logs how many entries were recorded, reused and listed since the last report, once per build
/// (`ZEL_ACTION_SKIP_CHECK=verbose`).
fn report_entries() {
    if mode() != Mode::Verbose {
        return;
    }
    let n = |c: &AtomicU64| c.swap(0, Ordering::Relaxed);
    let (new, again, touched, reused, listed) = (
        n(&REC_NEW),
        n(&REC_AGAIN),
        n(&REC_AGAIN_TOUCHED),
        n(&REC_REUSED),
        n(&REC_LISTED),
    );
    let (finish, note, validate) = (
        n(&FINISH_US) / 1000,
        n(&NOTE_US) / 1000,
        n(&VALIDATE_US) / 1000,
    );
    let dirs = std::mem::take(
        &mut *LISTED_DIRS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let not_skipped = std::mem::take(
        &mut *NOT_SKIPPED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    if new + again + reused + listed + finish + note + validate == 0 && not_skipped.is_empty() {
        // Nothing to report yet: the calls keep counting towards the report that follows.
        return;
    }
    let calls = zel_vfs::call_counts::take();
    let calls: Vec<String> = calls
        .iter()
        .filter(|(_, c)| *c > 0)
        .map(|(name, c)| format!("{name} {c}"))
        .collect();
    eprintln!(
        "[zel-skip-check] file system calls since the last report: {}",
        if calls.is_empty() {
            "none".to_string()
        } else {
            calls.join(", ")
        }
    );
    eprintln!(
        "[zel-skip-check] entries: recorded first {new}, recorded again {again} (touched by a write {touched}), reused {reused}, directories listed {listed}; time in finish {finish} ms, in note_written {note} ms, validation pass {validate} ms (wall; the other times are summed over threads)"
    );
    for (reason, (count, examples)) in &not_skipped {
        eprintln!(
            "[zel-skip-check]   not skipped {count}x: {reason}; e.g. {}",
            examples.join("; ")
        );
    }
    let mut by_count: Vec<_> = dirs.iter().collect();
    by_count.sort_by_key(|(_, (c, e))| std::cmp::Reverse((*c, *e)));
    for (d, (c, e)) in by_count.into_iter().take(6) {
        eprintln!("[zel-skip-check]   listed {c}x ({e} entries): {d}");
    }
    let mut by_size: Vec<_> = dirs.iter().collect();
    by_size.sort_by_key(|(_, (c, e))| std::cmp::Reverse((*e, *c)));
    for (d, (c, e)) in by_size.into_iter().take(4) {
        eprintln!("[zel-skip-check]   largest listed: {e} entries, {c}x: {d}");
    }
}

/// Logs how the skip rule and the full check agreed since the last report (`ZEL_ACTION_SKIP_CHECK`).
pub fn report_build() {
    if !enabled() {
        return;
    }
    let (a, b, c) = (
        AGREE_SKIP.swap(0, Ordering::Relaxed),
        AGREE_RUN.swap(0, Ordering::Relaxed),
        CAUTIOUS.swap(0, Ordering::Relaxed),
    );
    report_entries();
    if a + b + c > 0 {
        let units: usize = STATES
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .map(|s| {
                s.table
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .units
                    .len()
            })
            .sum();
        eprintln!(
            "[zel-skip-check] build: agreed skippable {a}, agreed must run {b}, skip rule more cautious {c} ({units} entries tracked)"
        );
    }
}

/// Validates every recorded entry once per build (the first time an action asks): one `stat`
/// (and `readdir` for a directory) per entry, in parallel, however many actions share it.
fn ensure_validated(st: &State, fs: &dyn FileSystem, execroot: &PathFragment) {
    let build = BUILD.load(Ordering::Acquire);
    if st.pass_build.load(Ordering::Acquire) == build {
        return;
    }
    let _guard = st
        .pass_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if st.pass_build.load(Ordering::Acquire) == build {
        return;
    }
    let validate_started = std::time::Instant::now();
    let changed: Vec<bool> = {
        let t = st
            .table
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let n = t.units.len();
        let threads = std::thread::available_parallelism()
            .map_or(4, std::num::NonZero::get)
            .min(16);
        let chunk = n.div_ceil(threads).max(1);
        let mut out = vec![false; n];
        std::thread::scope(|scope| {
            for (ci, slice) in out.chunks_mut(chunk).enumerate() {
                let t = &*t;
                scope.spawn(move || {
                    for (i, slot) in slice.iter_mut().enumerate() {
                        let u = &t.units[ci * chunk + i];
                        *slot = is_racy(&u.sig, u.recorded_ms)
                            || sig_of(fs, &execroot.get_relative_str(&u.path)) != u.sig;
                    }
                });
            }
        });
        out
    };
    let mut t = st
        .table
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (u, c) in t.units.iter_mut().zip(&changed) {
        u.changed = u.written || *c;
    }
    {
        let mut w = st
            .writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        w.base += w.paths.len();
        w.paths.clear();
    }
    VALIDATE_US.fetch_add(
        validate_started.elapsed().as_micros() as u64,
        Ordering::Relaxed,
    );
    let mut state = vec![0u8; t.units.len()];
    for id in 0..t.units.len() {
        settle_tree_changed(&mut t.units, &mut state, id);
    }
    st.pass_build.store(build, Ordering::Release);
}

fn settle_tree_changed(units: &mut [Unit], state: &mut [u8], id: usize) -> bool {
    if state[id] == 1 {
        return units[id].tree_changed;
    }
    state[id] = 1;
    let mut tc = units[id].changed;
    let children: Vec<u32> = units[id].children.iter().map(|c| c.0).collect();
    for c in children {
        tc |= settle_tree_changed(units, state, c as usize);
    }
    units[id].tree_changed = tc;
    tc
}

/// What `execute_action_inner` knows about the action it is running, for [`finish`].
struct Pending {
    primary: String,
    action_key: String,
    env_digest: String,
    declared_inputs: Vec<String>,
    outputs: Vec<String>,
    unconditional: bool,
}

thread_local! {
    static PENDING: RefCell<Vec<Pending>> = const { RefCell::new(Vec::new()) };
}

/// The number of actions noted on this thread; pass it to [`finish`].
pub fn mark() -> usize {
    PENDING.with(|p| p.borrow().len())
}

/// Notes the key, environment and paths of the action about to be checked on this thread.
pub fn begin(
    primary: &str,
    action_key: &str,
    env_digest: &str,
    declared_inputs: &[String],
    outputs: Vec<String>,
    unconditional: bool,
) {
    PENDING.with(|p| {
        p.borrow_mut().push(Pending {
            primary: primary.to_string(),
            action_key: action_key.to_string(),
            env_digest: env_digest.to_string(),
            declared_inputs: declared_inputs.to_vec(),
            outputs,
            unconditional,
        });
    });
}

/// Whether the recorded verdict of `primary` says the action can be skipped now: same key and
/// environment, and nothing it depends on differs from what was recorded (as validated at the
/// start of the build, and updated by the actions that ran since).
pub fn would_skip(
    primary: &str,
    action_key: &str,
    env_digest: &str,
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    unconditional: bool,
) -> Result<(), String> {
    would_skip_with(
        primary,
        action_key,
        env_digest,
        fs,
        execroot,
        unconditional,
        &|_| false,
    )
}

/// [`would_skip`], where `vouch` says whether an entry of the footprint that is not on disk (known
/// only remotely) is still good: it is, as long as its lease lasts. Without it the action is
/// never skipped.
pub fn would_skip_with(
    primary: &str,
    action_key: &str,
    env_digest: &str,
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    unconditional: bool,
    vouch: &dyn Fn(&str) -> bool,
) -> Result<(), String> {
    if unconditional {
        return Err("runs unconditionally".into());
    }
    let st = state(execroot);
    ensure_validated(&st, fs, execroot);
    let verdict = {
        let m = st
            .verdicts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match m.get(primary) {
            Some(v) => v.clone(),
            None => return Err("no verdict recorded".into()),
        }
    };
    if let Some(why) = &verdict.unusable {
        return Err(format!("footprint not usable: {why}"));
    }
    if verdict.action_key != action_key {
        return Err("action key changed".into());
    }
    if verdict.env_digest != env_digest {
        return Err("environment changed".into());
    }
    let t = st
        .table
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for &(id, version) in &verdict.footprint {
        let u = &t.units[id as usize];
        if u.version != version || u.tree_changed {
            return Err(format!(
                "{} {}",
                u.path,
                if u.version != version {
                    "was recorded again by another action"
                } else {
                    "changed"
                }
            ));
        }
    }
    drop(t);
    if let Some(rel) = verdict.absent.iter().find(|rel| !vouch(rel)) {
        return Err(format!("footprint not usable: {rel} is absent from disk"));
    }
    Ok(())
}

/// Compares the skip rule with the full check. `Err` means the skip rule would have skipped an
/// action that has to run.
pub fn compare(
    primary: &str,
    skip: &Result<(), String>,
    full_check_says_up_to_date: bool,
    full_reason: &str,
) -> Result<(), String> {
    match (skip, full_check_says_up_to_date) {
        (Ok(()), true) => {
            AGREE_SKIP.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        (Err(_), false) => {
            AGREE_RUN.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        (Err(why), true) => {
            CAUTIOUS.fetch_add(1, Ordering::Relaxed);
            if mode() == Mode::Verbose {
                eprintln!("[zel-skip-check] {primary}: not skippable ({why}), but up to date");
            }
            Ok(())
        }
        (Ok(()), false) => Err(format!(
            "ZEL_ACTION_SKIP_CHECK: {primary} could have been skipped, but the action cache check \
             says it must run ({full_reason})"
        )),
    }
}

/// The files of the tree artifact `dir` as listed when nothing under it had changed since, if
/// that listing is still good. Otherwise `Err` holds what [`remember_tree_listing`] needs to
/// store the listing computed instead (`None`: the directory is not tracked).
pub fn tree_listing(
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    dir: &str,
) -> Result<std::sync::Arc<Vec<String>>, Option<(u32, u32)>> {
    let st = state(execroot);
    ensure_validated(&st, fs, execroot);
    let t = st
        .table
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(&id) = t.ids.get(dir) else {
        return Err(None);
    };
    let u = &t.units[id as usize];
    if u.tree_changed || u.sig.names.is_none() {
        return Err(None);
    }
    match &u.listing {
        Some(l) => Ok(std::sync::Arc::clone(l)),
        None => Err(Some((id, u.version))),
    }
}

/// Keeps the listing of `dir` computed after [`tree_listing`] returned `token`, unless the
/// directory was recorded again or changed since.
pub fn remember_tree_listing(
    execroot: &PathFragment,
    dir: &str,
    token: (u32, u32),
    listing: std::sync::Arc<Vec<String>>,
) {
    let st = state(execroot);
    let mut t = st
        .table
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if t.ids.get(dir) != Some(&token.0) {
        return;
    }
    let u = &mut t.units[token.0 as usize];
    if u.version == token.1 && !u.tree_changed {
        u.listing = Some(listing);
    }
}

/// Marks the outputs of an action that ran, and the directories above them, as changed.
fn note_written(st: &State, outputs: &[String]) {
    let started = std::time::Instant::now();
    note_written_inner(st, outputs);
    NOTE_US.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
}

fn note_written_inner(st: &State, outputs: &[String]) {
    let mut t = st
        .table
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    st.writes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .paths
        .extend(outputs.iter().cloned());
    for out in outputs {
        let mut path = out.as_str();
        loop {
            if let Some(&id) = t.ids.get(path) {
                let u = &mut t.units[id as usize];
                u.written = true;
                u.changed = true;
                u.tree_changed = true;
                u.touched = true;
            }
            match path.rsplit_once('/') {
                Some((parent, _)) => path = parent,
                None => break,
            }
        }
    }
    // Units below an output (a tree artifact) are rewritten with it.
    for out in outputs {
        let mut stack = vec![out.clone()];
        while let Some(dir) = stack.pop() {
            stack.extend(t.subdirs.get(&dir).cloned().unwrap_or_default());
            let ids = t.by_parent.get(&dir).cloned().unwrap_or_default();
            for id in ids {
                let u = &mut t.units[id as usize];
                u.written = true;
                u.changed = true;
                u.tree_changed = true;
                u.touched = true;
            }
        }
    }
}

/// The id, version and whether it is absent from disk of the entry for `rel` when it can be used
/// without recording it again: unchanged since the last build, or recorded by this build and not
/// touched since (within one build nothing but the actions writes an entry). Links, and
/// directories with one below them, are only used when unchanged since the last build.
fn reusable(t: &Table, rel: &str, cur_build: u64) -> Option<(u32, u32, bool)> {
    let &id = t.ids.get(rel)?;
    let u = &t.units[id as usize];
    if !u.tree_changed || (u.build == cur_build && !u.touched && !u.aliased) {
        REC_REUSED.fetch_add(1, Ordering::Relaxed);
        Some((id, u.version, u.sig.target.is_none()))
    } else {
        None
    }
}

/// The unit for `rel`, recorded as it is now, and its version. `None` when it cannot be tracked.
/// One path being recorded: whoever needs it waits on `done` and is woken only when this path is
/// finished, not when any other path is.
#[derive(Default)]
struct Slot {
    done: Mutex<bool>,
    finished: Condvar,
}

/// Holds the right to record one path; releases it and wakes the threads waiting for it when dropped.
struct Claimed<'a> {
    st: &'a State,
    rel: String,
    slot: Arc<Slot>,
}

impl Drop for Claimed<'_> {
    fn drop(&mut self) {
        self.st
            .recording
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.rel);
        *self
            .slot
            .done
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.slot.finished.notify_all();
    }
}

enum Claim<'a> {
    Mine(Claimed<'a>),
    Done,
}

/// Takes the right to record `rel`, or waits until the thread that has it is done. A thread
/// only waits for paths below the ones it holds, so threads never wait on each other in a circle.
fn claim<'a>(st: &'a State, rel: &str) -> Claim<'a> {
    let slot = {
        let mut busy = st
            .recording
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(other) = busy.get(rel) {
            Arc::clone(other)
        } else {
            let slot = Arc::new(Slot::default());
            busy.insert(rel.to_string(), Arc::clone(&slot));
            return Claim::Mine(Claimed {
                st,
                rel: rel.to_string(),
                slot,
            });
        }
    };
    let mut done = slot
        .done
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while !*done {
        done = slot
            .finished
            .wait(done)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    Claim::Done
}

fn ensure_unit(
    st: &State,
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    rel: &str,
    now_ms: u64,
    depth: usize,
) -> Option<(u32, u32)> {
    let cur_build = BUILD.load(Ordering::Acquire);
    let writes_before = {
        let t = st
            .table
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(found) = reusable(&t, rel, cur_build) {
            return Some((found.0, found.1));
        }
        match t.ids.get(rel) {
            Some(&id) => {
                REC_AGAIN.fetch_add(1, Ordering::Relaxed);
                if t.units[id as usize].touched {
                    REC_AGAIN_TOUCHED.fetch_add(1, Ordering::Relaxed);
                }
            }
            None => {
                REC_NEW.fetch_add(1, Ordering::Relaxed);
            }
        }
        if t.units.len() > MAX_UNITS || depth > 200 {
            return None;
        }
        // Read under the table lock: a write noted after this is found when recording.
        st.writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    };
    let _claim = loop {
        match claim(st, rel) {
            Claim::Mine(c) => break c,
            // Another thread recorded it while this one waited: use that, or try to take it.
            Claim::Done => {
                let t = st
                    .table
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(found) = reusable(&t, rel, cur_build) {
                    return Some((found.0, found.1));
                }
            }
        }
    };
    let abs = execroot.get_relative_str(rel);
    let sig = sig_of(fs, &abs);
    let mut children = Vec::new();
    if let Some(names) = &sig.names {
        for name in names {
            children.push(ensure_unit(
                st,
                fs,
                execroot,
                &format!("{rel}/{name}"),
                now_ms,
                depth + 1,
            )?);
        }
    }
    let racy = is_racy(&sig, now_ms);
    let mut t = st
        .table
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let written = st
        .writes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .written_since(writes_before, rel);
    let aliased =
        sig.link != sig.target || children.iter().any(|&(c, _)| t.units[c as usize].aliased);
    let tree_changed = racy
        || children
            .iter()
            .any(|&(c, _)| t.units[c as usize].tree_changed);
    if let Some(&id) = t.ids.get(rel) {
        let u = &mut t.units[id as usize];
        if u.sig != sig || u.children != children || u.changed || u.tree_changed {
            u.version += 1;
            u.listing = None;
        }
        u.sig = sig;
        u.children = children;
        u.recorded_ms = now_ms;
        u.written = false;
        u.changed = racy;
        u.tree_changed = tree_changed;
        u.build = cur_build;
        u.aliased = aliased;
        u.touched = written;
        Some((id, u.version))
    } else {
        let id = t.units.len() as u32;
        t.units.push(Unit {
            path: rel.to_string(),
            sig,
            recorded_ms: now_ms,
            version: 0,
            children,
            listing: None,
            written: false,
            changed: racy,
            tree_changed,
            build: cur_build,
            aliased,
            touched: written,
        });
        t.ids.insert(rel.to_string(), id);
        let parent = rel.rsplit_once('/').map_or("", |(p, _)| p);
        t.by_parent.entry(parent.to_string()).or_default().push(id);
        t.register_dir(parent);
        Some((id, 0))
    }
}

/// Notes that the action with primary output `primary` was not skipped because of `reason`.
pub fn not_skipped(primary: &str, reason: &str) {
    if mode() != Mode::Verbose {
        return;
    }
    // The path of a changed input is an example, not part of the reason.
    let (kind, example) = if matches!(reason, "action key changed" | "environment changed") {
        (reason, primary.to_string())
    } else if let Some(path) = reason.strip_suffix(" changed") {
        ("an input changed", format!("{path} (for {primary})"))
    } else if let Some(path) = reason.strip_suffix(" was recorded again by another action") {
        (
            "an input was recorded again by another action",
            format!("{path} (for {primary})"),
        )
    } else if let Some((kind, why)) = reason
        .strip_prefix("footprint not usable: ")
        .and_then(|why| {
            why.split_once(" is absent from disk")
                .map(|(path, _)| ("footprint not usable: an entry is absent from disk", path))
        })
        .or_else(|| {
            reason
                .strip_prefix("footprint not usable: ")
                .and_then(|why| {
                    why.strip_suffix(" cannot be tracked")
                        .map(|path| ("footprint not usable: an entry cannot be tracked", path))
                })
        })
    {
        (kind, format!("{why} (for {primary})"))
    } else {
        (reason, primary.to_string())
    };
    let mut m = NOT_SKIPPED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let e = m.entry(kind.to_string()).or_default();
    e.0 += 1;
    if e.1.len() < 3 {
        e.1.push(example);
    }
}

/// The action noted by the last [`begin`] on this thread was skipped: its verdict stays as it is.
pub fn skipped() {
    PENDING.with(|p| {
        p.borrow_mut().pop();
    });
}

/// Records the verdict of the action `begin` was called for since `mark` when it is up to
/// date or ran successfully; forgets it otherwise. `ran` says whether the action ran (it wrote its
/// outputs). `discovered` are the inputs discovered by the last run (from the action cache entry).
pub fn finish(
    mark: usize,
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    succeeded: bool,
    ran: bool,
    discovered: &[String],
    outputs: &[String],
) {
    finish_at(
        mark,
        fs,
        execroot,
        succeeded,
        ran,
        discovered,
        outputs,
        now_ms(),
    );
}

#[allow(clippy::too_many_arguments)]
fn finish_at(
    mark: usize,
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    succeeded: bool,
    ran: bool,
    discovered: &[String],
    outputs: &[String],
    now_ms: u64,
) {
    let started = std::time::Instant::now();
    finish_at_inner(
        mark, fs, execroot, succeeded, ran, discovered, outputs, now_ms,
    );
    FINISH_US.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
}

#[allow(clippy::too_many_arguments)]
fn finish_at_inner(
    mark: usize,
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    succeeded: bool,
    ran: bool,
    discovered: &[String],
    outputs: &[String],
    now_ms: u64,
) {
    let Some(p) = PENDING.with(|p| {
        let mut p = p.borrow_mut();
        (p.len() > mark).then(|| p.pop()).flatten()
    }) else {
        // The action stopped before it was checked (an early failure may already have removed
        // its outputs): whatever was recorded for it is stale.
        if ran || !succeeded {
            let st = state(execroot);
            note_written(&st, outputs);
            if let Some(primary) = outputs.first() {
                st.verdicts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(primary);
            }
        }
        return;
    };
    let st = state(execroot);
    if ran || !succeeded {
        note_written(&st, &p.outputs);
    }
    if !succeeded || p.unconditional {
        st.verdicts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&p.primary);
        return;
    }
    let mut unusable: Option<String> = None;
    let mut absent_entries: Vec<String> = Vec::new();
    let mut footprint: Vec<(u32, u32)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let cur_build = BUILD.load(Ordering::Acquire);
    let rels: Vec<&String> = p
        .declared_inputs
        .iter()
        .chain(discovered)
        .chain(&p.outputs)
        .filter(|rel| seen.insert(rel.as_str()))
        .collect();
    // Most entries are shared with other actions and already recorded: one look at the table.
    let found: Vec<Option<(u32, u32, bool)>> = {
        let t = st
            .table
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rels.iter()
            .map(|rel| reusable(&t, rel, cur_build))
            .collect()
    };
    for (rel, found) in rels.into_iter().zip(found) {
        match found {
            Some((id, version, absent)) => {
                // An entry that is not on disk (an input or output known only remotely, whose
                // lease would have to be looked at) is not something to skip over.
                if absent {
                    absent_entries.push(rel.clone());
                }
                footprint.push((id, version));
            }
            None => match ensure_unit(&st, fs, execroot, rel, now_ms, 0) {
                Some(u) => {
                    let absent = st
                        .table
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .units[u.0 as usize]
                        .sig
                        .target
                        .is_none();
                    if absent {
                        absent_entries.push(rel.clone());
                    }
                    footprint.push(u);
                }
                None => {
                    unusable.get_or_insert_with(|| format!("{rel} cannot be tracked"));
                }
            },
        }
    }
    let verdict = Verdict {
        action_key: p.action_key,
        env_digest: p.env_digest,
        footprint,
        unusable,
        absent: absent_entries,
    };
    st.verdicts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(p.primary, verdict);
}

/// Forgets every verdict and entry (a clean, or a new output base).
pub fn forget_all() {
    STATES
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

/// `(agreed skippable, agreed must run, skip rule more cautious)` since the last build began.
pub fn counts() -> (u64, u64, u64) {
    (
        AGREE_SKIP.load(Ordering::Relaxed),
        AGREE_RUN.load(Ordering::Relaxed),
        CAUTIOUS.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `would_skip` as the first action of a new build calls it.
    fn would_skip(
        primary: &str,
        key: &str,
        env: &str,
        fs: &dyn FileSystem,
        root: &PathFragment,
        unconditional: bool,
    ) -> Result<(), String> {
        BUILD.fetch_add(1, Ordering::AcqRel);
        super::would_skip(primary, key, env, fs, root, unconditional)
    }

    fn fs() -> zel_vfs::LocalFileSystem {
        zel_vfs::LocalFileSystem::new(zel_vfs::DigestHashFunction::Sha256)
    }

    fn frag(r: &std::path::Path) -> PathFragment {
        PathFragment::create(&r.to_string_lossy())
    }

    fn root(name: &str) -> std::path::PathBuf {
        let r = std::env::temp_dir().join(format!("zel-verdicts-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&r);
        std::fs::create_dir_all(&r).unwrap();
        r
    }

    /// Writes a file and moves its timestamps back so it is not racy.
    fn write_old(path: &std::path::Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        let old = SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    fn ms(t: SystemTime) -> u64 {
        t.duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    fn record(r: &std::path::Path, primary: &str, key: &str, inputs: &[&str], unconditional: bool) {
        record_at(
            r,
            primary,
            key,
            inputs,
            unconditional,
            ms(SystemTime::now() + Duration::from_secs(60)),
        );
    }

    fn record_at(
        r: &std::path::Path,
        primary: &str,
        key: &str,
        inputs: &[&str],
        unconditional: bool,
        now_ms: u64,
    ) {
        let mark = mark();
        begin(
            primary,
            key,
            "env",
            &inputs.iter().map(ToString::to_string).collect::<Vec<_>>(),
            vec![primary.to_string()],
            unconditional,
        );
        finish_at(mark, &fs(), &frag(r), true, false, &[], &[], now_ms);
    }

    #[test]
    fn skippable_until_a_dependency_or_the_key_changes() {
        let r = root("basic");
        write_old(&r.join("in.txt"), "a");
        write_old(
            &r.join("out/skippable_until_a_dependency_or_the_key_changes/o"),
            "o",
        );
        assert!(would_skip(
            "out/skippable_until_a_dependency_or_the_key_changes/o",
            "k",
            "env",
            &fs(),
            &frag(&r),
            false
        )
        .is_err());
        record(
            &r,
            "out/skippable_until_a_dependency_or_the_key_changes/o",
            "k",
            &["in.txt"],
            false,
        );
        assert_eq!(
            would_skip(
                "out/skippable_until_a_dependency_or_the_key_changes/o",
                "k",
                "env",
                &fs(),
                &frag(&r),
                false
            ),
            Ok(())
        );
        assert!(would_skip(
            "out/skippable_until_a_dependency_or_the_key_changes/o",
            "k2",
            "env",
            &fs(),
            &frag(&r),
            false
        )
        .is_err());
        assert!(would_skip(
            "out/skippable_until_a_dependency_or_the_key_changes/o",
            "k",
            "env2",
            &fs(),
            &frag(&r),
            false
        )
        .is_err());
        assert!(would_skip(
            "out/skippable_until_a_dependency_or_the_key_changes/o",
            "k",
            "env",
            &fs(),
            &frag(&r),
            true
        )
        .is_err());
        // A same-size rewrite with the old mtime restored still changes the ctime / inode.
        std::fs::write(r.join("in.txt"), "b").unwrap();
        assert!(would_skip(
            "out/skippable_until_a_dependency_or_the_key_changes/o",
            "k",
            "env",
            &fs(),
            &frag(&r),
            false
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn a_directory_that_gains_a_file_changes_the_footprint() {
        let r = root("tree");
        write_old(&r.join("tree/a"), "a");
        write_old(
            &r.join("out/a_directory_that_gains_a_file_changes_the_footprint/o"),
            "o",
        );
        record(
            &r,
            "out/a_directory_that_gains_a_file_changes_the_footprint/o",
            "k",
            &["tree"],
            false,
        );
        assert_eq!(
            would_skip(
                "out/a_directory_that_gains_a_file_changes_the_footprint/o",
                "k",
                "env",
                &fs(),
                &frag(&r),
                false
            ),
            Ok(())
        );
        write_old(&r.join("tree/b"), "b");
        assert!(would_skip(
            "out/a_directory_that_gains_a_file_changes_the_footprint/o",
            "k",
            "env",
            &fs(),
            &frag(&r),
            false
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn a_missing_output_and_recent_changes_are_never_skipped() {
        let r = root("racy");
        write_old(&r.join("in.txt"), "a");
        write_old(
            &r.join("out/a_missing_output_and_recent_changes_are_never_skipped/o"),
            "o",
        );
        record(
            &r,
            "out/a_missing_output_and_recent_changes_are_never_skipped/o",
            "k",
            &["in.txt"],
            false,
        );
        std::fs::remove_file(r.join("out/a_missing_output_and_recent_changes_are_never_skipped/o"))
            .unwrap();
        assert!(would_skip(
            "out/a_missing_output_and_recent_changes_are_never_skipped/o",
            "k",
            "env",
            &fs(),
            &frag(&r),
            false
        )
        .is_err());
        // A file written just now is racy: the verdict is unusable.
        std::fs::write(r.join("fresh"), "x").unwrap();
        let now_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        record_at(
            &r,
            "out/a_missing_output_and_recent_changes_are_never_skipped/f",
            "k",
            &["fresh"],
            false,
            now_ms,
        );
        assert!(would_skip(
            "out/a_missing_output_and_recent_changes_are_never_skipped/f",
            "k",
            "env",
            &fs(),
            &frag(&r),
            false
        )
        .is_err());
        // Failed and unconditional actions leave no verdict.
        record(
            &r,
            "out/a_missing_output_and_recent_changes_are_never_skipped/u",
            "k",
            &["in.txt"],
            true,
        );
        assert!(would_skip(
            "out/a_missing_output_and_recent_changes_are_never_skipped/u",
            "k",
            "env",
            &fs(),
            &frag(&r),
            false
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn actions_sharing_a_big_directory_share_its_entries() {
        let r = root("shared");
        for i in 0..1500 {
            write_old(&r.join(format!("sysroot/f{i}.h")), "h");
        }
        let before = state(&frag(&r)).table.read().unwrap().units.len();
        for a in 0..200 {
            write_old(&r.join(format!("src/{a}.c")), "c");
            write_old(&r.join(format!("out/shared/{a}.o")), "o");
            let primary = format!("out/shared/{a}.o");
            record(
                &r,
                &primary,
                "k",
                &["sysroot", &format!("src/{a}.c")],
                false,
            );
        }
        let added = state(&frag(&r)).table.read().unwrap().units.len() - before;
        // The 1,500 headers are tracked once, not once per action.
        assert!(added < 1500 + 200 * 4, "{added} entries");
        for a in 0..200 {
            let primary = format!("out/shared/{a}.o");
            let v = state(&frag(&r))
                .verdicts
                .lock()
                .unwrap()
                .get(&primary)
                .unwrap()
                .clone();
            assert!(v.footprint.len() < 10, "{}", v.footprint.len());
        }
        assert_eq!(
            would_skip("out/shared/7.o", "k", "env", &fs(), &frag(&r), false),
            Ok(())
        );
        // One header edited: every action that reads the directory must be considered changed.
        std::fs::write(r.join("sysroot/f3.h"), "changed").unwrap();
        for a in [0, 7, 199] {
            let primary = format!("out/shared/{a}.o");
            assert!(would_skip(&primary, "k", "env", &fs(), &frag(&r), false).is_err());
        }
        let _ = std::fs::remove_dir_all(&r);
    }

    /// `cargo test -p zel-exec --release --lib bench_shared -- --ignored --nocapture`
    #[test]
    #[ignore = "benchmark"]
    fn bench_shared_directory() {
        let r = root("bench");
        let headers = 17_000;
        let actions = 3_000;
        for i in 0..headers {
            write_old(&r.join(format!("sysroot/d{}/f{i}.h", i % 50)), "h");
        }
        let t = std::time::Instant::now();
        for a in 0..actions {
            write_old(&r.join(format!("src/{a}.c")), "c");
            write_old(&r.join(format!("out/bench/{a}.o")), "o");
            let primary = format!("out/bench/{a}.o");
            record(
                &r,
                &primary,
                "k",
                &["sysroot", &format!("src/{a}.c")],
                false,
            );
        }
        eprintln!("record {actions} actions: {:?}", t.elapsed());
        let t = std::time::Instant::now();
        BUILD.fetch_add(1, Ordering::AcqRel);
        ensure_validated(&state(&frag(&r)), &fs(), &frag(&r));
        eprintln!(
            "validation pass over {} entries: {:?}",
            state(&frag(&r)).table.read().unwrap().units.len(),
            t.elapsed()
        );
        let t = std::time::Instant::now();
        for a in 0..actions {
            let primary = format!("out/bench/{a}.o");
            super::would_skip(&primary, "k", "env", &fs(), &frag(&r), false).unwrap();
        }
        eprintln!("{actions} skip checks: {:?}", t.elapsed());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn an_action_that_stops_before_its_check_forgets_its_verdict() {
        let r = root("early");
        write_old(&r.join("in.txt"), "a");
        write_old(&r.join("out/early/o"), "o");
        record(&r, "out/early/o", "k", &["in.txt"], false);
        assert_eq!(
            would_skip("out/early/o", "k", "env", &fs(), &frag(&r), false),
            Ok(())
        );
        // The action failed before `begin` ran: finish is called without a pending action.
        finish(
            mark(),
            &fs(),
            &frag(&r),
            false,
            false,
            &[],
            &["out/early/o".to_string()],
        );
        assert!(would_skip("out/early/o", "k", "env", &fs(), &frag(&r), false).is_err());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn marks_of_a_running_build_survive_another_validation_pass() {
        let r = root("marks");
        write_old(&r.join("in.txt"), "a");
        write_old(&r.join("out/marks/o"), "o");
        record(&r, "out/marks/o", "k", &["in.txt"], false);
        note_written(&state(&frag(&r)), &["in.txt".to_string()]);
        // Another root's build starts: this root validates again, but the mark stays.
        BUILD.fetch_add(1, Ordering::AcqRel);
        ensure_validated(&state(&frag(&r)), &fs(), &frag(&r));
        assert!(super::would_skip("out/marks/o", "k", "env", &fs(), &frag(&r), false).is_err());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn an_input_that_is_not_on_disk_is_never_skipped_over() {
        let r = root("absent");
        write_old(&r.join("out/absent/o"), "o");
        // An input known only remotely is absent locally.
        record(&r, "out/absent/o", "k", &["not_downloaded.h"], false);
        assert!(would_skip("out/absent/o", "k", "env", &fs(), &frag(&r), false).is_err());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn an_entry_known_only_remotely_is_skipped_over_while_it_is_vouched_for() {
        let r = root("vouched");
        write_old(&r.join("out/vouched/o"), "o");
        record(&r, "out/vouched/o", "k", &["not_downloaded.h"], false);
        let with = |vouch: &dyn Fn(&str) -> bool| {
            BUILD.fetch_add(1, Ordering::AcqRel);
            super::would_skip_with("out/vouched/o", "k", "env", &fs(), &frag(&r), false, vouch)
        };
        assert!(with(&|rel| rel == "not_downloaded.h").is_ok());
        let why = with(&|_| false).unwrap_err();
        assert!(
            why.contains("footprint not usable") && why.contains("not_downloaded.h"),
            "{why}"
        );
        // The entry shows up on disk after all: that is a change, whatever is said about it.
        write_old(&r.join("not_downloaded.h"), "h");
        assert!(with(&|_| true).is_err());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn a_tree_listing_is_kept_until_something_under_the_directory_changes() {
        let r = root("listing");
        write_old(&r.join("tree/a"), "a");
        write_old(&r.join("tree/sub/b"), "b");
        write_old(&r.join("out/listing/o"), "o");
        let listing = |r: &std::path::Path| {
            BUILD.fetch_add(1, Ordering::AcqRel);
            tree_listing(&fs(), &frag(r), "tree")
        };
        // Not tracked before an action depending on it was recorded.
        assert!(matches!(listing(&r), Err(None)));
        record(&r, "out/listing/o", "k", &["tree"], false);
        let Err(Some(token)) = listing(&r) else {
            panic!("tracked directory without a listing")
        };
        let files = std::sync::Arc::new(vec!["tree/a".to_string(), "tree/sub/b".to_string()]);
        remember_tree_listing(&frag(&r), "tree", token, files);
        assert_eq!(listing(&r).unwrap().len(), 2);
        // A nested file edited: the listing is not used.
        std::fs::write(r.join("tree/sub/b"), "changed").unwrap();
        assert!(matches!(listing(&r), Err(None)));
        // Recorded again, the directory gets a new version and no listing.
        record(&r, "out/listing/o", "k", &["tree"], false);
        assert!(matches!(listing(&r), Err(Some(_))));
        let _ = std::fs::remove_dir_all(&r);
    }

    /// An entry below an output is rewritten with it even when nothing above it was recorded.
    #[test]
    fn everything_below_a_written_output_is_marked_written() {
        let r = root("below-output");
        std::fs::create_dir_all(r.join("tree/sub")).unwrap();
        std::fs::write(r.join("tree/sub/file"), "one").unwrap();
        std::fs::create_dir_all(r.join("tree/a/b")).unwrap();
        std::fs::write(r.join("tree/a/b/deep"), "one").unwrap();
        let (fs, root) = (fs(), frag(&r));
        let st = state(&root);
        let now = now_ms() + 10_000;
        ensure_unit(&st, &fs, &root, "tree/sub/file", now, 0).unwrap();
        ensure_unit(&st, &fs, &root, "tree/sub", now, 0).unwrap();
        ensure_unit(&st, &fs, &root, "tree/a/b/deep", now, 0).unwrap();
        note_written(&st, &["tree".to_string()]);
        let t = st.table.read().unwrap();
        for p in ["tree/sub/file", "tree/sub", "tree/a/b/deep"] {
            let u = &t.units[t.ids[p] as usize];
            assert!(u.written && u.touched && u.tree_changed, "{p}");
        }
        drop(t);
        let _ = std::fs::remove_dir_all(&r);
    }

    /// Threads that need the same directory at once all get the one recording of it.
    #[test]
    fn threads_recording_the_same_directory_share_one_recording() {
        let r = root("same-directory");
        std::fs::create_dir_all(r.join("d/e")).unwrap();
        for i in 0..20 {
            std::fs::write(r.join(format!("d/f{i}")), "x").unwrap();
            std::fs::write(r.join(format!("d/e/g{i}")), "x").unwrap();
        }
        let (fs, root) = (fs(), frag(&r));
        let st = state(&root);
        let now = now_ms() + 10_000;
        let results: Vec<_> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..8)
                .map(|i| {
                    let (st, fs, root) = (&st, &fs, &root);
                    s.spawn(move || {
                        let p = if i % 2 == 0 { "d" } else { "d/e" };
                        (p, ensure_unit(st, fs, root, p, now, 0).unwrap())
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (p, got) in &results {
            assert_eq!(got, &results.iter().find(|(q, _)| q == p).unwrap().1, "{p}");
        }
        assert_eq!(st.table.read().unwrap().units.len(), 42);
        assert!(st.recording.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&r);
    }

    /// A link shows what is written to its target, which `note_written` knows by another name.
    #[cfg(unix)]
    #[test]
    fn a_link_to_an_output_is_recorded_again_after_the_output_is_written() {
        let r = root("link-to-output");
        std::fs::write(r.join("out"), "one").unwrap();
        std::os::unix::fs::symlink(r.join("out"), r.join("link")).unwrap();
        let (fs, root) = (fs(), frag(&r));
        let st = state(&root);
        let first = ensure_unit(&st, &fs, &root, "link", now_ms(), 0).unwrap();
        std::fs::write(r.join("out"), "second").unwrap();
        note_written(&st, &["out".to_string()]);
        let second = ensure_unit(&st, &fs, &root, "link", now_ms(), 0).unwrap();
        assert_ne!(
            first.1, second.1,
            "the link still shows the first state of its target"
        );
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn only_skipping_an_action_that_must_run_is_an_error() {
        assert!(compare("p", &Ok(()), true, "UpToDate").is_ok());
        assert!(compare("p", &Err("x".into()), false, "DifferentDeps").is_ok());
        assert!(compare("p", &Err("x".into()), true, "UpToDate").is_ok());
        let e = compare("p", &Ok(()), false, "DifferentDeps").unwrap_err();
        assert!(e.contains("could have been skipped"), "{e}");
    }
}
