//! Structural model of Bazel's `NestedSet` (`NestedSet.java` constructor / `NestedSetBuilder`),
//! enough to reproduce `NestedSetFingerprintCache` (action keys fingerprint the nesting).

use std::sync::Arc;

/// `Order.ordinal()`.
pub const STABLE_ORDER: i32 = 0;
pub const COMPILE_ORDER: i32 = 1;
pub const LINK_ORDER: i32 = 2;
pub const NAIVE_LINK_ORDER: i32 = 3;

/// A child of a set: a direct element or a (>= 2 element) transitive array.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NNode<E> {
    Leaf(E),
    Arr(Arc<Vec<NNode<E>>>),
}

/// A nested set: `children == None` is the empty set; a single element is stored as a bare leaf.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NSet<E> {
    pub order: i32,
    pub children: Option<NNode<E>>,
}

impl<E> Default for NSet<E> {
    fn default() -> Self {
        NSet {
            order: COMPILE_ORDER,
            children: None,
        }
    }
}

impl<E: Clone + Eq + std::hash::Hash> NSet<E> {
    pub fn empty(order: i32) -> Self {
        NSet {
            order,
            children: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.children.is_none()
    }

    /// `NestedSetBuilder.build()` of a builder with `direct` items (`add`/`addAll`, deduplicated)
    /// and `transitive` sets (`addTransitive`, empty sets ignored, identical arrays collapsed).
    pub fn build(order: i32, direct: Vec<E>, transitive: Vec<NSet<E>>) -> Self {
        let mut d: Vec<E> = Vec::with_capacity(direct.len());
        {
            // Hashed dedup: `Vec::contains` is quadratic in the number of direct elements.
            let mut seen: std::collections::HashSet<E> = std::collections::HashSet::new();
            for e in direct {
                if seen.insert(e.clone()) {
                    d.push(e);
                }
            }
        }
        let mut t: Vec<NSet<E>> = Vec::new();
        // Identity of the arrays already taken: a linear scan per part is quadratic when a
        // runfiles merge joins thousands of parts at once.
        let mut seen_arrays: std::collections::HashSet<*const Vec<NNode<E>>> =
            std::collections::HashSet::new();
        for s in transitive {
            if s.is_empty() {
                continue;
            }
            // `CompactHashSet<NestedSet>`: identity (`NestedSet` has no `equals`).
            let dup = match &s.children {
                Some(NNode::Arr(b)) => !seen_arrays.insert(Arc::as_ptr(b)),
                _ => false,
            };
            if !dup {
                t.push(s);
            }
        }
        if d.is_empty() && t.is_empty() {
            return Self::empty(order);
        }
        // `NestedSetBuilder.build`: LINK_ORDER reverses both direct and transitive before building
        // the postorder array, then reverses the flattened unique output on `toList()`.
        if order == LINK_ORDER {
            d.reverse();
            t.reverse();
        }
        if t.len() == 1 && d.len() <= 1 {
            let cand = &t[0];
            if cand.order == order {
                let reuse = match (d.first(), &cand.children) {
                    (None, _) => true,
                    (Some(x), Some(NNode::Leaf(y))) => x == y,
                    _ => false,
                };
                if reuse {
                    return cand.clone();
                }
            }
        }
        let mut children: Vec<NNode<E>> = Vec::new();
        let mut hoisted: std::collections::HashSet<E> = std::collections::HashSet::new();
        if order == NAIVE_LINK_ORDER {
            // Preorder: direct elements first, then transitive children.
            for e in d {
                if hoisted.insert(e.clone()) {
                    children.push(NNode::Leaf(e));
                }
            }
            for s in &t {
                match &s.children {
                    Some(NNode::Arr(a)) => children.push(NNode::Arr(a.clone())),
                    Some(NNode::Leaf(x)) if hoisted.insert(x.clone()) => {
                        children.push(NNode::Leaf(x.clone()));
                    }
                    Some(NNode::Leaf(_)) => {}
                    None => {}
                }
            }
        } else {
            // Postorder (STABLE/COMPILE/LINK): transitive children first, then direct elements.
            for s in &t {
                match &s.children {
                    Some(NNode::Arr(a)) => children.push(NNode::Arr(a.clone())),
                    Some(NNode::Leaf(x)) if hoisted.insert(x.clone()) => {
                        children.push(NNode::Leaf(x.clone()));
                    }
                    Some(NNode::Leaf(_)) => {}
                    None => {}
                }
            }
            for e in d {
                if !hoisted.contains(&e) {
                    children.push(NNode::Leaf(e));
                }
            }
        }
        let node = match children.len() {
            0 => return Self::empty(order),
            1 => children.pop().unwrap(),
            _ => NNode::Arr(Arc::new(children)),
        };
        NSet {
            order,
            children: Some(node),
        }
    }

    /// Flattened deduplicated elements in `NestedSet.toList()` traversal order.
    pub fn to_vec(&self) -> Vec<E> {
        fn walk<E: Clone + Eq + std::hash::Hash>(
            n: &NNode<E>,
            visited: &mut std::collections::HashSet<usize>,
            seen: &mut std::collections::HashSet<E>,
            out: &mut Vec<E>,
        ) {
            match n {
                NNode::Leaf(e) => {
                    if seen.insert(e.clone()) {
                        out.push(e.clone());
                    }
                }
                NNode::Arr(a) => {
                    if visited.insert(Arc::as_ptr(a) as usize) {
                        a.iter().for_each(|c| walk(c, visited, seen, out));
                    }
                }
            }
        }
        let mut v = Vec::new();
        let mut visited = std::collections::HashSet::new();
        let mut seen = std::collections::HashSet::new();
        if let Some(c) = &self.children {
            walk(c, &mut visited, &mut seen, &mut v);
        }
        if self.order == LINK_ORDER {
            v.reverse();
        }
        v
    }
}

impl<E> zel_util::serialization::Encode for NNode<E>
where
    E: zel_util::serialization::Encode + Send + Sync + 'static,
{
    fn encode(
        &self,
        w: &mut zel_util::serialization::Writer,
    ) -> zel_util::serialization::Result<()> {
        match self {
            NNode::Leaf(e) => {
                w.write_u8(0);
                e.encode(w)
            }
            NNode::Arr(children) => {
                w.write_u8(1);
                // Shared sub-arrays are the point of a nested set: memoize by allocation.
                w.write_arc(children, zel_util::serialization::Encode::encode)
            }
        }
    }
}

impl<E> zel_util::serialization::Decode for NNode<E>
where
    E: zel_util::serialization::Decode + Send + Sync + 'static,
{
    fn decode(
        r: &mut zel_util::serialization::Reader<'_>,
    ) -> zel_util::serialization::Result<Self> {
        match r.read_u8()? {
            0 => Ok(NNode::Leaf(E::decode(r)?)),
            1 => Ok(NNode::Arr(r.read_arc(|r| Vec::<NNode<E>>::decode(r))?)),
            other => Err(zel_util::serialization::SerializationError::malformed(
                format!("NNode tag {other}"),
            )),
        }
    }
}

impl<E> zel_util::serialization::Encode for NSet<E>
where
    E: zel_util::serialization::Encode + Send + Sync + 'static,
{
    fn encode(
        &self,
        w: &mut zel_util::serialization::Writer,
    ) -> zel_util::serialization::Result<()> {
        self.order.encode(w)?;
        self.children.encode(w)
    }
}

impl<E> zel_util::serialization::Decode for NSet<E>
where
    E: zel_util::serialization::Decode + Send + Sync + 'static,
{
    fn decode(
        r: &mut zel_util::serialization::Reader<'_>,
    ) -> zel_util::serialization::Result<Self> {
        Ok(NSet {
            order: zel_util::serialization::Decode::decode(r)?,
            children: zel_util::serialization::Decode::decode(r)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn singleton_transitive_is_hoisted_and_deduplicated() {
        let leaf = NSet::build(STABLE_ORDER, vec!["b"], vec![]);
        let s = NSet::build(STABLE_ORDER, vec!["b"], vec![leaf.clone()]);
        assert_eq!(s.to_vec(), vec!["b"]);
        let leaf2 = NSet::build(STABLE_ORDER, vec!["c"], vec![]);
        let s = NSet::build(STABLE_ORDER, vec!["a"], vec![leaf, leaf2]);
        assert_eq!(s.to_vec(), vec!["b", "c", "a"]);
    }

    #[test]
    fn link_and_naive_link_orders_deduplicate_and_order_like_bazel() {
        let direct = NSet::build(LINK_ORDER, vec!["A", "B", "C", "A"], vec![]);
        assert_eq!(direct.to_vec(), vec!["A", "B", "C"]);

        let dep_a = NSet::build(LINK_ORDER, vec!["a", "shared"], vec![]);
        let dep_b = NSet::build(LINK_ORDER, vec!["b", "shared"], vec![]);
        let top = NSet::build(LINK_ORDER, vec!["top"], vec![dep_a, dep_b]);
        assert_eq!(top.to_vec(), vec!["top", "a", "b", "shared"]);

        let pre_leaf = NSet::build(NAIVE_LINK_ORDER, vec!["b", "c"], vec![]);
        let pre_top = NSet::build(NAIVE_LINK_ORDER, vec!["a", "b"], vec![pre_leaf]);
        assert_eq!(pre_top.to_vec(), vec!["a", "b", "c"]);
    }
}

#[cfg(test)]
mod dedup_tests {
    use super::*;

    #[test]
    fn dedups_direct_and_flattens_in_order() {
        let inner = NSet::build(COMPILE_ORDER, vec![3, 1, 3, 4], vec![]);
        let s = NSet::build(COMPILE_ORDER, vec![5, 1, 5, 2], vec![inner.clone(), inner]);
        assert_eq!(s.to_vec(), vec![3, 1, 4, 5, 2]);
        let l = NSet::build(NAIVE_LINK_ORDER, vec![2, 2, 1], vec![]);
        assert_eq!(l.to_vec(), vec![2, 1]);
    }

    #[test]
    #[ignore]
    fn bench_large_dedup() {
        let n = 20_000u32;
        let t = std::time::Instant::now();
        let s = NSet::build(COMPILE_ORDER, (0..n).chain(0..n).collect(), vec![]);
        assert_eq!(s.to_vec().len(), n as usize);
        eprintln!("build+to_vec of {n} elements: {:?}", t.elapsed());
    }
}
