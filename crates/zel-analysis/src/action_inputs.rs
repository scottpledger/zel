//! The inputs of an action, kept as Bazel keeps them: a few direct artifacts plus the shared
//! nested sets (`NestedSet<Artifact>`) the action was built from. Flattening happens when a
//! consumer needs the list, so thousands of actions that depend on the same header sets share
//! those sets instead of each holding its own flat copy.

use std::sync::Arc;

use zel_builtins::cc_internal::HeaderInfoData;
use zel_starlark::types::depset::Depset;

use crate::objects::artifact_of;
use crate::Artifact;

/// How many times a list has been flattened (for the memory census).
pub static FLATTENS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Clone)]
enum Segment {
    Files(Vec<Artifact>),
    /// A depset of files, flattened with `Depset::to_list` (members that are not files are
    /// skipped, as `cc_artifacts` does).
    Set(Arc<Depset>),
    /// The headers a C++ compilation context holds once for all the actions of a target.
    Headers(Arc<HeaderInfoData>, HeaderPart),
}

/// Which list of a [`HeaderInfoData`] a segment reads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HeaderPart {
    Transitive,
    Textual,
}

/// An ordered list of artifacts made of direct files and shared depsets.
///
/// Reading it always yields the same list the former flat `Vec<Artifact>` held: segments in the
/// order they were added, each depset flattened in its own order.
#[derive(Clone, Default)]
pub struct ActionInputs {
    segments: Vec<Segment>,
}

impl ActionInputs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, a: Artifact) {
        match self.segments.last_mut() {
            Some(Segment::Files(v)) => v.push(a),
            _ => self.segments.push(Segment::Files(vec![a])),
        }
    }

    pub fn extend(&mut self, items: impl IntoIterator<Item = Artifact>) {
        for a in items {
            self.push(a);
        }
    }

    /// Adds a depset of files without flattening it.
    pub fn extend_set(&mut self, set: Arc<Depset>) {
        if !set.is_empty() {
            self.segments.push(Segment::Set(set));
        }
    }

    /// (artifacts held directly, shared sets), for the memory census.
    pub fn shape(&self) -> (usize, usize) {
        let mut files = 0;
        let mut sets = 0;
        for s in &self.segments {
            match s {
                Segment::Files(v) => files += v.len(),
                Segment::Set(_) | Segment::Headers(..) => sets += 1,
            }
        }
        (files, sets)
    }

    /// Adds the transitive and textual headers of a compilation context without copying them.
    pub fn extend_headers(&mut self, hi: Arc<HeaderInfoData>) {
        self.segments
            .push(Segment::Headers(hi.clone(), HeaderPart::Transitive));
        self.segments
            .push(Segment::Headers(hi, HeaderPart::Textual));
    }

    /// Calls `f` for the artifacts of this list, reading each shared segment only the first time
    /// it is seen across calls that share `seen`. For consumers that collect a set of inputs over
    /// many actions: thousands of actions of a target hold the same header list, and
    /// re-reading it per action only repeats what the set already has. Order and
    /// de-duplication within an action are not preserved.
    pub fn visit_shared(
        &self,
        seen: &mut std::collections::HashSet<(usize, u8)>,
        mut f: impl FnMut(Artifact),
    ) {
        for s in &self.segments {
            match s {
                Segment::Files(v) => v.iter().cloned().for_each(&mut f),
                shared => {
                    if seen.insert(segment_key(shared)) {
                        shared_files(shared).iter().cloned().for_each(&mut f);
                    }
                }
            }
        }
    }

    pub fn clear(&mut self) {
        self.segments.clear();
    }

    /// The flat list. Cheap when nothing is shared.
    pub fn to_vec(&self) -> Vec<Artifact> {
        FLATTENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let [Segment::Files(v)] = self.segments.as_slice() {
            return v.clone();
        }
        if let Some(out) = self.flatten_one_run() {
            return out;
        }
        let mut out = Vec::new();
        for s in &self.segments {
            match s {
                Segment::Files(v) => out.extend(v.iter().cloned()),
                shared => out.extend(shared_files(shared).iter().cloned()),
            }
        }
        // De-duplicated by exec path, first occurrence wins (`dedup` of the former flat list).
        let keep: Vec<bool> = {
            let mut seen: std::collections::HashSet<&str, FastBuildHasher> =
                std::collections::HashSet::with_capacity_and_hasher(out.len(), FastBuildHasher);
            out.iter()
                .map(|a| seen.insert(a.exec_path.path_string()))
                .collect()
        };
        let mut keep = keep.into_iter();
        out.retain(|_| keep.next().unwrap_or(true));
        out
    }

    /// The common shape: some own files, one run of shared segments, some more own files. The
    /// run is merged and de-duplicated once and kept (see [`run_memo`]), so each action only
    /// checks its few own files against it instead of hashing every artifact again.
    fn flatten_one_run(&self) -> Option<Vec<Artifact>> {
        let first = self
            .segments
            .iter()
            .position(|s| !matches!(s, Segment::Files(_)))?;
        let end = self.segments[first..]
            .iter()
            .position(|s| matches!(s, Segment::Files(_)))
            .map_or(self.segments.len(), |n| first + n);
        if self.segments[end..]
            .iter()
            .any(|s| !matches!(s, Segment::Files(_)))
        {
            return None;
        }
        let own = |segs: &[Segment]| -> Vec<Artifact> {
            segs.iter()
                .flat_map(|s| match s {
                    Segment::Files(v) => v.as_slice(),
                    _ => &[],
                })
                .cloned()
                .collect()
        };
        let (prefix, suffix) = (own(&self.segments[..first]), own(&self.segments[end..]));
        let run = run_memo(&self.segments[first..end]);

        // Own files first (de-duplicated among themselves), then the run without the artifacts
        // an own file already supplies, then the trailing own files not seen so far.
        let mut seen: std::collections::HashSet<&str, FastBuildHasher> =
            std::collections::HashSet::with_hasher(FastBuildHasher);
        let mut out: Vec<Artifact> =
            Vec::with_capacity(prefix.len() + run.list.len() + suffix.len());
        for a in &prefix {
            if seen.insert(a.exec_path.path_string()) {
                out.push(a.clone());
            }
        }
        let mut skip: Vec<u32> = out
            .iter()
            .filter_map(|a| run.position_of(a.exec_path.path_string()))
            .collect();
        skip.sort_unstable();
        let mut next_skip = skip.iter().copied().peekable();
        for (i, a) in run.list.iter().enumerate() {
            if next_skip.peek() == Some(&(i as u32)) {
                next_skip.next();
                continue;
            }
            out.push(a.clone());
        }
        for a in &suffix {
            let path = a.exec_path.path_string();
            if run.position_of(path).is_none() && seen.insert(path) {
                out.push(a.clone());
            }
        }
        Some(out)
    }

    /// The flat list, borrowed when it is held flat already.
    pub fn as_slice(&self) -> Option<&[Artifact]> {
        match self.segments.as_slice() {
            [] => Some(&[]),
            [Segment::Files(v)] => Some(v),
            _ => None,
        }
    }

    pub fn iter(&self) -> std::vec::IntoIter<Artifact> {
        self.to_vec().into_iter()
    }

    /// How many artifacts the segments hold before de-duplication across them (the length of the
    /// list as it was concatenated).
    pub fn raw_len(&self) -> usize {
        self.segments
            .iter()
            .map(|s| match s {
                Segment::Files(v) => v.len(),
                Segment::Set(d) => d.to_list().iter().filter_map(artifact_of).count(),
                Segment::Headers(hi, part) => {
                    header_values(hi, *part).filter_map(artifact_of).count()
                }
            })
            .sum()
    }

    pub fn len(&self) -> usize {
        self.to_vec().len()
    }

    pub fn is_empty(&self) -> bool {
        self.segments.iter().all(|s| match s {
            Segment::Files(v) => v.is_empty(),
            Segment::Set(d) => d.to_list().iter().all(|v| artifact_of(v).is_none()),
            Segment::Headers(hi, part) => {
                header_values(hi, *part).all(|v| artifact_of(v).is_none())
            }
        })
    }

    pub fn first(&self) -> Option<Artifact> {
        self.to_vec().into_iter().next()
    }

    pub fn contains(&self, a: &Artifact) -> bool {
        self.to_vec().contains(a)
    }

    /// De-duplicates by exec path. A list that holds shared sets is de-duplicated when it is
    /// flattened, so this only has work to do on a plain list.
    pub fn dedup(&mut self) {
        if let [Segment::Files(v)] = &mut self.segments[..] {
            let mut seen = std::collections::HashSet::new();
            let keep: Vec<bool> = v
                .iter()
                .map(|a| seen.insert(a.exec_path.path_string().to_string()))
                .collect();
            let mut keep = keep.into_iter();
            v.retain(|_| keep.next().unwrap_or(true));
        }
    }

    /// Flattens into one owned list for in-place edits (loses the sharing).
    pub fn make_flat(&mut self) -> &mut Vec<Artifact> {
        if !matches!(self.segments.as_slice(), [Segment::Files(_)]) {
            let flat = self.to_vec();
            self.segments = vec![Segment::Files(flat)];
        }
        match &mut self.segments[0] {
            Segment::Files(v) => v,
            _ => unreachable!("flattened above"),
        }
    }
}

fn segment_key(s: &Segment) -> (usize, u8) {
    match s {
        Segment::Set(d) => (Arc::as_ptr(d) as usize, 0),
        Segment::Headers(hi, part) => (Arc::as_ptr(hi) as usize, 1 + *part as u8),
        Segment::Files(v) => (v.as_ptr() as usize, 3),
    }
}

type Memo = std::collections::HashMap<(usize, u8), (Segment, Arc<[Artifact]>)>;
static MEMO: std::sync::LazyLock<std::sync::RwLock<Memo>> =
    std::sync::LazyLock::new(Default::default);

/// A fast, non-cryptographic hasher for the path sets built while flattening: SipHash on tens of
/// thousands of path strings per action dominated the cost.
#[derive(Default, Clone, Copy)]
struct FastHasher(u64);

impl std::hash::Hasher for FastHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.0;
        let (chunks, remainder) = bytes.as_chunks::<8>();
        for c in chunks {
            h = (h.rotate_left(5) ^ u64::from_le_bytes(*c)).wrapping_mul(K);
        }
        for &b in remainder {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
        self.0 = h;
    }
}

#[derive(Default, Clone, Copy)]
struct FastBuildHasher;

impl std::hash::BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;
    fn build_hasher(&self) -> FastHasher {
        FastHasher::default()
    }
}

/// The flattened files of a shared segment, computed once per command and kept in a memo until
/// [`clear_flatten_memo`]: thousands of actions flatten the same few sets, and re-walking a
/// depset (hashing every value) for each of them costs far more than holding the result for the
/// length of one command.
fn shared_files(s: &Segment) -> Arc<[Artifact]> {
    let key = segment_key(s);
    if let Some((_, files)) = MEMO
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
    {
        return files.clone();
    }
    let files: Arc<[Artifact]> = match s {
        Segment::Files(v) => v.as_slice().into(),
        Segment::Set(d) => d.to_list().iter().filter_map(artifact_of).collect(),
        Segment::Headers(hi, part) => header_values(hi, *part).filter_map(artifact_of).collect(),
    };
    MEMO.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        // The entry keeps the segment alive, so its address cannot be reused while it is cached.
        .insert(key, (s.clone(), files.clone()));
    files
}

/// A run of shared segments merged and de-duplicated, with a lookup by path.
struct RunMemo {
    list: Vec<Artifact>,
    /// `(hash of the path, index in list)`, sorted.
    index: Vec<(u64, u32)>,
}

fn path_hash(path: &str) -> u64 {
    use std::hash::Hasher;
    let mut h = FastHasher::default();
    h.write(path.as_bytes());
    h.finish()
}

impl RunMemo {
    fn position_of(&self, path: &str) -> Option<u32> {
        let h = path_hash(path);
        let start = self.index.partition_point(|&(x, _)| x < h);
        self.index[start..]
            .iter()
            .take_while(|&&(x, _)| x == h)
            .map(|&(_, i)| i)
            .find(|&i| self.list[i as usize].exec_path.path_string() == path)
    }
}

type RunKey = Vec<(usize, u8)>;
type RunMemos = std::collections::HashMap<RunKey, (Vec<Segment>, Arc<RunMemo>)>;
static RUNS: std::sync::LazyLock<std::sync::RwLock<RunMemos>> =
    std::sync::LazyLock::new(Default::default);

fn run_memo(run: &[Segment]) -> Arc<RunMemo> {
    let key: RunKey = run.iter().map(segment_key).collect();
    if let Some((_, memo)) = RUNS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
    {
        return memo.clone();
    }
    let mut list: Vec<Artifact> = Vec::new();
    for s in run {
        list.extend(shared_files(s).iter().cloned());
    }
    let keep: Vec<bool> = {
        let mut seen: std::collections::HashSet<&str, FastBuildHasher> =
            std::collections::HashSet::with_capacity_and_hasher(list.len(), FastBuildHasher);
        list.iter()
            .map(|a| seen.insert(a.exec_path.path_string()))
            .collect()
    };
    let mut keep = keep.into_iter();
    list.retain(|_| keep.next().unwrap_or(true));
    let mut index: Vec<(u64, u32)> = list
        .iter()
        .enumerate()
        .map(|(i, a)| (path_hash(a.exec_path.path_string()), i as u32))
        .collect();
    index.sort_unstable();
    let memo = Arc::new(RunMemo { list, index });
    RUNS.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        // The entry keeps the segments alive, so their addresses cannot be reused while cached.
        .insert(key, (run.to_vec(), memo.clone()));
    memo
}

/// Called when a command ends: forgets the merged runs (cheap to rebuild) and the flattened
/// segments no action refers to any more, so the memo does not keep discarded analyses alive.
/// Segments still held by live actions stay, so a build that changes nothing does not flatten
/// them again.
pub fn clear_flatten_memo() {
    crate::starlark_rule::clear_tool_lists();
    RUNS.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    let mut memo = MEMO
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Forgetting a set can leave the sets nested in it unused (a memoized parent holds its
    // children), so repeat until nothing more goes.
    loop {
        // Handles the memo itself holds per underlying set (a header list is held once per part).
        let mut held: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        for key in memo.keys() {
            *held.entry(key.0).or_insert(0) += 1;
        }
        let before = memo.len();
        memo.retain(|key, (segment, _)| {
            let count = match segment {
                Segment::Set(d) => Arc::strong_count(d),
                Segment::Headers(hi, _) => Arc::strong_count(hi),
                Segment::Files(_) => 0,
            };
            count > held.get(&key.0).copied().unwrap_or(0)
        });
        if memo.len() == before {
            break;
        }
    }
}

fn header_values(
    hi: &HeaderInfoData,
    part: HeaderPart,
) -> impl Iterator<Item = &zel_starlark::types::value::Value> {
    match part {
        HeaderPart::Transitive => hi.transitive_headers.iter(),
        HeaderPart::Textual => hi.textual_headers.iter(),
    }
}

impl From<Vec<Artifact>> for ActionInputs {
    fn from(v: Vec<Artifact>) -> Self {
        if v.is_empty() {
            Self::default()
        } else {
            Self {
                segments: vec![Segment::Files(v)],
            }
        }
    }
}

impl FromIterator<Artifact> for ActionInputs {
    fn from_iter<I: IntoIterator<Item = Artifact>>(iter: I) -> Self {
        iter.into_iter().collect::<Vec<_>>().into()
    }
}

impl IntoIterator for &ActionInputs {
    type Item = Artifact;
    type IntoIter = std::vec::IntoIter<Artifact>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl PartialEq for ActionInputs {
    fn eq(&self, other: &Self) -> bool {
        self.to_vec() == other.to_vec()
    }
}

impl Eq for ActionInputs {}

impl std::fmt::Debug for ActionInputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.to_vec()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_starlark::types::depset::DepsetOrder;
    use zel_starlark::types::value::Value;
    use zel_vfs::PathFragment;

    fn art(name: &str) -> Artifact {
        Artifact::source(
            PathFragment::create(name),
            crate::Label::parse_canonical("//pkg:t").expect("label"),
        )
    }

    fn set_of(names: &[&str]) -> Arc<Depset> {
        let values = names
            .iter()
            .map(|n| crate::objects::file_value(&art(n)))
            .collect();
        Arc::new(Depset::new(DepsetOrder::Default, values, Vec::new()).expect("depset"))
    }

    fn paths(v: &[Artifact]) -> Vec<String> {
        v.iter()
            .map(|a| a.exec_path.path_string().to_string())
            .collect()
    }

    #[test]
    fn toolchain_files_are_flattened_once_per_set_of_depsets() {
        let a = set_of(&["x/a", "x/b"]);
        let b = set_of(&["x/b", "x/c"]);
        let loose = crate::objects::file_value(&art("x/loose"));
        let tc = crate::starlark_rule::mk_struct(vec![
            (
                "_builtin_include_files",
                crate::starlark_rule::mk_list(vec![loose]),
            ),
            ("compiler_files", Value::Depset(a)),
            ("_all_files", Value::Depset(b)),
        ]);
        let fields = [
            "compiler_files",
            "missing",
            "_all_files",
            "_builtin_include_files",
        ];
        let first = crate::starlark_rule::cc_toolchain_files(Some(&tc), &fields);
        assert_eq!(paths(&first), ["x/a", "x/b", "x/c", "x/loose"]);
        let second = crate::starlark_rule::cc_toolchain_files(Some(&tc), &fields);
        assert!(Arc::ptr_eq(&first, &second));
        // Same paths but a different artifact (here a tree artifact) must not reuse the list.
        let mut tree = art("x/loose");
        tree.is_tree_artifact = true;
        let tc2 = crate::starlark_rule::mk_struct(vec![(
            "_builtin_include_files",
            crate::starlark_rule::mk_list(vec![crate::objects::file_value(&tree)]),
        )]);
        let loose_only = ["_builtin_include_files"];
        let plain = crate::starlark_rule::cc_toolchain_files(Some(&tc), &loose_only);
        let treed = crate::starlark_rule::cc_toolchain_files(Some(&tc2), &loose_only);
        assert!(!plain[0].is_tree_artifact);
        assert!(treed[0].is_tree_artifact);
        clear_flatten_memo();
        let third = crate::starlark_rule::cc_toolchain_files(Some(&tc), &fields);
        assert!(!Arc::ptr_eq(&first, &third));
        assert_eq!(paths(&third), paths(&first));
    }

    #[test]
    fn flattening_keeps_order_and_drops_later_duplicates() {
        let mut inputs = ActionInputs::from(vec![art("src.cc"), art("a.h")]);
        inputs.extend_set(set_of(&["a.h", "b.h", "c.h"]));
        inputs.extend_set(set_of(&["c.h", "d.h"]));
        inputs.push(art("tool"));
        inputs.push(art("b.h"));
        assert_eq!(
            paths(&inputs.to_vec()),
            ["src.cc", "a.h", "b.h", "c.h", "d.h", "tool"]
        );
    }

    #[test]
    fn the_run_fast_path_matches_the_plain_flatten() {
        // Own files around one run, with overlaps in every direction.
        let mut inputs = ActionInputs::from(vec![art("x"), art("b.h"), art("x")]);
        inputs.extend_set(set_of(&["a.h", "b.h"]));
        inputs.extend_set(set_of(&["b.h", "c.h", "x"]));
        inputs.extend([art("c.h"), art("z"), art("z"), art("a.h")]);
        let fast = paths(&inputs.to_vec());
        // The naive result: concatenate everything, keep the first of each path.
        let mut naive = Vec::new();
        for p in [
            "x", "b.h", "x", "a.h", "b.h", "b.h", "c.h", "x", "c.h", "z", "z", "a.h",
        ] {
            if !naive.iter().any(|q| q == p) {
                naive.push(p.to_string());
            }
        }
        assert_eq!(fast, naive);
        // Reading it twice (second time from the memo) gives the same list.
        assert_eq!(paths(&inputs.to_vec()), naive);
    }

    #[test]
    fn a_shared_set_is_visited_once_across_actions() {
        let shared = set_of(&["a.h", "b.h"]);
        let mut first = ActionInputs::from(vec![art("one.cc")]);
        first.extend_set(shared.clone());
        let mut second = ActionInputs::from(vec![art("two.cc")]);
        second.extend_set(shared);
        let mut seen = std::collections::HashSet::new();
        let mut got = Vec::new();
        first.visit_shared(&mut seen, |a| got.push(a));
        second.visit_shared(&mut seen, |a| got.push(a));
        assert_eq!(paths(&got), ["one.cc", "a.h", "b.h", "two.cc"]);
    }

    #[test]
    fn clearing_the_memo_releases_sets_no_action_holds() {
        let set = set_of(&["a.h", "b.h"]);
        let mut inputs = ActionInputs::from(vec![art("x.cc")]);
        inputs.extend_set(set.clone());
        assert_eq!(paths(&inputs.to_vec()), ["x.cc", "a.h", "b.h"]);
        // Held by the action's inputs and by the memo.
        let weak = Arc::downgrade(&set);
        drop(set);
        clear_flatten_memo();
        assert!(weak.upgrade().is_some(), "a live action keeps its set");
        drop(inputs);
        clear_flatten_memo();
        assert!(weak.upgrade().is_none(), "nothing else refers to it");
    }
}
