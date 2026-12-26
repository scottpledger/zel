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
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};
use zel_vfs::{FileSystem, PathFragment};

/// Largest directory (entries) whose contents a verdict records; bigger ones make the verdict
/// unusable.
const MAX_DIR_ENTRIES: usize = 200_000;
/// An entry changed this recently could change again without its signature changing (coarse
/// timestamps), so a verdict that depends on one is never used.
const RACY_WINDOW: Duration = Duration::from_secs(2);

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

/// Whether check mode is on (`ZEL_ACTION_SKIP_CHECK`).
pub fn enabled() -> bool {
    mode() != Mode::Off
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
    let target = fs.stat(path, true).ok();
    let names = target.as_ref().filter(|t| t.is_directory).map(|_| {
        let mut names: Vec<String> = fs
            .readdir(path)
            .map(|e| e.into_iter().map(|d| d.name).collect())
            .unwrap_or_default();
        names.sort();
        names
    });
    Sig {
        link: fs.stat(path, false).ok().map(|st| entry_sig(&st)),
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

#[derive(Clone, Debug)]
struct Verdict {
    action_key: String,
    env_digest: String,
    /// Entries the action depends on, by path relative to the execution root.
    footprint: Vec<(String, Sig)>,
    /// The footprint could not be recorded reliably; never skip.
    unusable: bool,
}

static VERDICTS: LazyLock<Mutex<HashMap<String, Verdict>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static AGREE_SKIP: AtomicU64 = AtomicU64::new(0);
static AGREE_RUN: AtomicU64 = AtomicU64::new(0);
static CAUTIOUS: AtomicU64 = AtomicU64::new(0);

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
/// environment, and nothing it depends on has a different signature.
pub fn would_skip(
    primary: &str,
    action_key: &str,
    env_digest: &str,
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    unconditional: bool,
) -> Result<(), String> {
    if unconditional {
        return Err("runs unconditionally".into());
    }
    let verdict = {
        let m = VERDICTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match m.get(primary) {
            Some(v) => v.clone(),
            None => return Err("no verdict recorded".into()),
        }
    };
    if verdict.unusable {
        return Err("footprint not usable".into());
    }
    if verdict.action_key != action_key {
        return Err("action key changed".into());
    }
    if verdict.env_digest != env_digest {
        return Err("environment changed".into());
    }
    for (rel, sig) in &verdict.footprint {
        if sig_of(fs, &execroot.get_relative_str(rel)) != *sig {
            return Err(format!("{rel} changed"));
        }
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

/// Records the verdict of the action `begin` was called for since `mark` when it is up to
/// date or ran successfully; forgets it otherwise. `discovered` are the inputs discovered by the
/// last run (from the action cache entry).
pub fn finish(
    mark: usize,
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    succeeded: bool,
    discovered: &[String],
) {
    let now_ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    finish_at(mark, fs, execroot, succeeded, discovered, now_ms);
}

fn finish_at(
    mark: usize,
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    succeeded: bool,
    discovered: &[String],
    now_ms: u64,
) {
    let Some(p) = PENDING.with(|p| {
        let mut p = p.borrow_mut();
        (p.len() > mark).then(|| p.pop()).flatten()
    }) else {
        return;
    };
    let mut m = VERDICTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !succeeded || p.unconditional {
        m.remove(&p.primary);
        return;
    }
    drop(m);
    let mut unusable = false;
    let mut footprint: Vec<(String, Sig)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut stack: Vec<String> = p
        .declared_inputs
        .iter()
        .chain(discovered)
        .chain(&p.outputs)
        .cloned()
        .collect();
    while let Some(rel) = stack.pop() {
        if !seen.insert(rel.clone()) {
            continue;
        }
        if footprint.len() > MAX_DIR_ENTRIES {
            unusable = true;
            break;
        }
        let abs = execroot.get_relative_str(&rel);
        let sig = sig_of(fs, &abs);
        if is_racy(&sig, now_ms) {
            unusable = true;
        }
        if sig.target.as_ref().is_some_and(|t| t.is_dir) {
            // A directory (a tree artifact): its entries are part of the footprint.
            match &sig.names {
                Some(names) => {
                    for name in names {
                        stack.push(format!("{rel}/{name}"));
                    }
                }
                None => unusable = true,
            }
        }
        footprint.push((rel, sig));
    }
    let verdict = Verdict {
        action_key: p.action_key,
        env_digest: p.env_digest,
        footprint,
        unusable,
    };
    VERDICTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(p.primary, verdict);
}

/// Forgets every verdict (a clean, or a new output base).
pub fn forget_all() {
    VERDICTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

/// `(agreed skippable, agreed must run, skip rule more cautious)` since the process started.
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
        finish_at(mark, &fs(), &frag(r), true, &[], now_ms);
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
    fn only_skipping_an_action_that_must_run_is_an_error() {
        assert!(compare("p", &Ok(()), true, "UpToDate").is_ok());
        assert!(compare("p", &Err("x".into()), false, "DifferentDeps").is_ok());
        assert!(compare("p", &Err("x".into()), true, "UpToDate").is_ok());
        let e = compare("p", &Ok(()), false, "DifferentDeps").unwrap_err();
        assert!(e.contains("could have been skipped"), "{e}");
    }
}
