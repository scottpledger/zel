//! Typed relative paths for the distinct path kinds Bazel distinguishes.
//!
//! These wrap [`PathFragment`] so that APIs can state which kind of relative path they take,
//! instead of passing `String`s. They are representation-neutral: they hold exactly the
//! normalized fragment, so adopting them changes no path text, digest or cache key.
//!
//! - [`RootRelativePath`]: relative to an artifact's root (`Artifact#getRootRelativePath`).
//! - [`ExecPath`]: relative to the execution root (`Artifact#getExecPath`), i.e. the root's
//!   own exec prefix (such as `bazel-out/k8-fastbuild/bin`) followed by the root-relative path.

use std::fmt;

use crate::PathFragment;

macro_rules! relative_path_newtype {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(PathFragment);

        impl $name {
            /// Wraps `fragment`, which must be relative.
            pub fn new(fragment: PathFragment) -> Result<Self, String> {
                if fragment.is_absolute() {
                    return Err(format!(
                        "{} must be relative: {fragment}",
                        stringify!($name)
                    ));
                }
                Ok(Self(fragment))
            }

            /// Wraps a fragment without validating it, for call sites that carry over a fragment
            /// already produced by Bazel-compatible path logic (some tests, like Bazel's own,
            /// use absolute fragments). Use [`Self::new`] or [`Self::parse`] for new input.
            pub fn from_fragment(fragment: PathFragment) -> Self {
                Self(fragment)
            }

            /// Normalizes `raw` and wraps it; fails if it is absolute.
            pub fn parse(raw: &str) -> Result<Self, String> {
                Self::new(PathFragment::create(raw))
            }

            pub fn empty() -> Self {
                Self(PathFragment::empty())
            }

            pub fn as_fragment(&self) -> &PathFragment {
                &self.0
            }

            pub fn into_fragment(self) -> PathFragment {
                self.0
            }

            pub fn as_str(&self) -> &str {
                self.0.path_string()
            }

            pub fn is_empty(&self) -> bool {
                self.0.is_empty()
            }

            /// Appends a relative `child`, normalizing the result.
            pub fn join(&self, child: &str) -> Result<Self, String> {
                let child = PathFragment::create(child);
                if child.is_absolute() {
                    return Err(format!("cannot join absolute path: {child}"));
                }
                Self::new(self.0.get_relative(&child))
            }

            pub fn parent(&self) -> Option<Self> {
                self.0.parent_directory().map(Self)
            }
        }

        /// Unvalidated, like [`PathFragment::from`]; see [`Self::from_fragment`].
        impl From<&str> for $name {
            fn from(raw: &str) -> Self {
                Self(PathFragment::create(raw))
            }
        }

        impl PartialEq<PathFragment> for $name {
            fn eq(&self, other: &PathFragment) -> bool {
                self.0 == *other
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        /// Read-only access to the fragment's methods (`path_string`, `base_name`, ...). The
        /// reverse conversion is explicit, so the kinds cannot be mixed up by assignment.
        impl std::ops::Deref for $name {
            type Target = PathFragment;

            fn deref(&self) -> &PathFragment {
                &self.0
            }
        }

        impl zel_util::serialization::Encode for $name {
            fn encode(
                &self,
                w: &mut zel_util::serialization::Writer,
            ) -> zel_util::serialization::Result<()> {
                self.0.encode(w)
            }
        }

        impl zel_util::serialization::Decode for $name {
            fn decode(
                r: &mut zel_util::serialization::Reader<'_>,
            ) -> zel_util::serialization::Result<Self> {
                // Unchecked like `from_fragment`: decoding must round-trip whatever was encoded.
                Ok(Self::from_fragment(
                    <PathFragment as zel_util::serialization::Decode>::decode(r)?,
                ))
            }
        }

        impl AsRef<PathFragment> for $name {
            fn as_ref(&self) -> &PathFragment {
                &self.0
            }
        }

        impl From<$name> for PathFragment {
            fn from(p: $name) -> PathFragment {
                p.0
            }
        }
    };
}

relative_path_newtype!(
    /// A path relative to an artifact root.
    RootRelativePath
);
relative_path_newtype!(
    /// A path relative to the execution root.
    ExecPath
);

impl RootRelativePath {
    /// The exec path of this artifact given its root's exec prefix (empty for source roots).
    ///
    /// Fails if joining would produce an absolute path (e.g. a bare drive like `C:` as prefix).
    pub fn to_exec_path(&self, root_exec_path: &ExecPath) -> Result<ExecPath, String> {
        ExecPath::new(root_exec_path.0.get_relative(&self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_util::serialization::{Decode, Encode, Reader, Writer};

    #[test]
    fn codec_matches_path_fragment_wire_format() {
        let frag = PathFragment::create("bazel-out/k8/bin/x");
        let mut a = Writer::new();
        frag.encode(&mut a).unwrap();
        let mut b = Writer::new();
        ExecPath::parse("bazel-out/k8/bin/x")
            .unwrap()
            .encode(&mut b)
            .unwrap();
        assert_eq!(a.into_bytes(), b.into_bytes());
        // Round-trips even absolute fragments (`from_fragment` is unchecked).
        let mut w = Writer::new();
        ExecPath::from_fragment(PathFragment::create("/abs"))
            .encode(&mut w)
            .unwrap();
        let bytes = w.into_bytes();
        let back = ExecPath::decode(&mut Reader::new(&bytes)).unwrap();
        assert_eq!(back.as_str(), "/abs");
    }

    #[test]
    fn rejects_absolute() {
        assert!(RootRelativePath::parse("/abs/x").is_err());
        assert!(ExecPath::parse("/abs/x").is_err());
    }

    #[test]
    fn normalizes_and_joins() {
        let p = RootRelativePath::parse("a//b/./c/../d").unwrap();
        assert_eq!(p.as_str(), "a/b/d");
        assert_eq!(p.join("e/f").unwrap().as_str(), "a/b/d/e/f");
        assert!(p.join("/x").is_err());
        assert_eq!(p.parent().unwrap().as_str(), "a/b");
    }

    #[test]
    fn exec_path_prefixes_root() {
        let rr = RootRelativePath::parse("pkg/out.txt").unwrap();
        let root = ExecPath::parse("bazel-out/k8-fastbuild/bin").unwrap();
        assert_eq!(
            rr.to_exec_path(&root).unwrap().as_str(),
            "bazel-out/k8-fastbuild/bin/pkg/out.txt"
        );
        assert_eq!(
            rr.to_exec_path(&ExecPath::empty()).unwrap().as_str(),
            "pkg/out.txt"
        );
    }

    #[test]
    fn join_never_yields_absolute() {
        let drive = RootRelativePath::new(PathFragment::create_already_normalized("C:")).unwrap();
        assert!(drive.join("x").is_err());
        let rr = RootRelativePath::parse("x").unwrap();
        assert!(rr
            .to_exec_path(&ExecPath::new(PathFragment::create_already_normalized("C:")).unwrap())
            .is_err());
    }

    #[test]
    fn display_matches_fragment() {
        let p = ExecPath::parse("x/y").unwrap();
        assert_eq!(p.to_string(), "x/y");
        assert_eq!(PathFragment::from(p).path_string(), "x/y");
    }
}
