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

    pub fn clear(&mut self) {
        self.segments.clear();
    }

    /// The flat list. Cheap when nothing is shared.
    pub fn to_vec(&self) -> Vec<Artifact> {
        FLATTENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let [Segment::Files(v)] = self.segments.as_slice() {
            return v.clone();
        }
        let mut out = Vec::new();
        for s in &self.segments {
            match s {
                Segment::Files(v) => out.extend(v.iter().cloned()),
                Segment::Set(d) => out.extend(d.to_list().iter().filter_map(artifact_of)),
                Segment::Headers(hi, part) => {
                    out.extend(header_values(hi, *part).filter_map(artifact_of))
                }
            }
        }
        // De-duplicated by exec path, first occurrence wins (`dedup` of the former flat list).
        let keep: Vec<bool> = {
            let mut seen = std::collections::HashSet::new();
            out.iter()
                .map(|a| seen.insert(a.exec_path.path_string()))
                .collect()
        };
        let mut keep = keep.into_iter();
        out.retain(|_| keep.next().unwrap_or(true));
        out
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
