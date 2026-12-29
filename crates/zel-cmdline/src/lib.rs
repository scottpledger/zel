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

//! Bazel Label, PackageIdentifier, RepositoryName, RepositoryMapping, and TargetPattern parsing.
//! Mirrors `src/main/java/com/google/devtools/build/lib/cmdline`.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use zel_vfs::{OsPathPolicy, PathFragment};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelSyntaxError(pub String);

impl fmt::Display for LabelSyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LabelSyntaxError {}

/// Exact port of `com.google.devtools.build.lib.cmdline.LabelValidator`.
/// Why a target name is invalid (`LabelValidator.validateTargetName`). `Display` matches Bazel's text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TargetNameError {
    #[error("empty target name")]
    Empty,
    #[error("target names may not start with '/'")]
    StartsWithSlash,
    #[error("target names may not contain up-level references '..'")]
    UpLevelReference,
    #[error("target names may not contain '.' as a path segment")]
    DotSegment,
    #[error("target names may not contain '//' path separators")]
    DoubleSlash,
    #[error(
        "target names may not end with carriage returns (perhaps the input source is CRLF-terminated)"
    )]
    EndsWithCarriageReturn,
    #[error("target names may not contain non-printable characters: '\\x{0:02X}'")]
    NonPrintable(u8),
    #[error("target names may not contain '{0}'")]
    InvalidCharacter(char),
    #[error("target names may not end with '/'")]
    EndsWithSlash,
}

impl From<TargetNameError> for String {
    fn from(e: TargetNameError) -> String {
        e.to_string()
    }
}

pub mod validator {
    use super::TargetNameError;

    pub const PACKAGE_NAME_ERROR: &str =
        "package names may contain A-Z, a-z, 0-9, or any of ' !\"#$%&'()*+,-./;<=>?[]^_`{|}~' (any ASCII character except 0-31, 127, ':', or '\\')";
    pub const PACKAGE_NAME_DOT_ERROR: &str = "package name component contains only '.' characters";

    fn is_allowed_in_package_name(c: char) -> bool {
        c.is_ascii_alphanumeric() || " !\"#$%&'()*+,-./;<=>?@[]^_`{|}~".contains(c)
    }

    fn is_always_allowed_in_target(c: char) -> bool {
        if !c.is_ascii() {
            return true;
        }
        c.is_ascii_alphanumeric() || " \"#$&'()*+,;<=>?[]{|}~".contains(c) || "!%-@^_`".contains(c)
    }

    pub fn validate_package_name(package_name: &str) -> Result<(), &'static str> {
        if package_name.is_empty() {
            return Ok(());
        }
        if package_name.starts_with('/') {
            return Err("package names may not start with '/'");
        }
        if !package_name.chars().all(is_allowed_in_package_name) {
            return Err(PACKAGE_NAME_ERROR);
        }
        if package_name.ends_with('/') {
            return Err("package names may not end with '/'");
        }

        let bytes = package_name.as_bytes();
        let mut non_dot = false;
        let mut last_slash = true;
        for i in (-1..(bytes.len() as isize)).rev() {
            let c = if i >= 0 { bytes[i as usize] } else { b'/' };
            if c == b'/' {
                if last_slash {
                    return Err("package names may not contain '//' path separators");
                }
                if !non_dot {
                    return Err(PACKAGE_NAME_DOT_ERROR);
                }
                non_dot = false;
                last_slash = true;
            } else {
                if c != b'.' {
                    non_dot = true;
                }
                last_slash = false;
            }
        }
        Ok(())
    }

    pub fn validate_target_name(target_name: &str) -> Result<(), TargetNameError> {
        if target_name.is_empty() {
            return Err(TargetNameError::Empty);
        }
        if target_name.starts_with('/') {
            return Err(TargetNameError::StartsWithSlash);
        }
        if target_name.starts_with('.') {
            if target_name.starts_with("../") || target_name == ".." {
                return Err(TargetNameError::UpLevelReference);
            } else if target_name == "." {
                return Ok(());
            } else if target_name.starts_with("./") {
                return Err(TargetNameError::DotSegment);
            }
        }
        if target_name.ends_with('\r') {
            return Err(TargetNameError::EndsWithCarriageReturn);
        }

        let bytes = target_name.as_bytes();
        for (ii, c) in target_name.char_indices() {
            if is_always_allowed_in_target(c) || c == '.' {
                continue;
            }
            if c == '/' {
                if target_name[ii..].starts_with("/../") {
                    return Err(TargetNameError::UpLevelReference);
                } else if target_name[ii..].starts_with("/./") {
                    return Err(TargetNameError::DotSegment);
                } else if target_name[ii..].starts_with("//") {
                    return Err(TargetNameError::DoubleSlash);
                }
                continue;
            }
            let b = bytes[ii];
            if b <= 0x1f || b == 0x7f {
                return Err(TargetNameError::NonPrintable(b));
            }
            return Err(TargetNameError::InvalidCharacter(c));
        }

        if target_name.ends_with("/..") {
            return Err(TargetNameError::UpLevelReference);
        }
        if target_name.ends_with("/.") {
            return Ok(());
        }
        if target_name.ends_with('/') {
            return Err(TargetNameError::EndsWithSlash);
        }
        Ok(())
    }
}

/// The canonical name of an external repository, matching `RepositoryName.java`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct RepositoryName {
    // Shared immutable strings: cloning a `RepositoryName` (and so a `Label`) is a few refcount
    // bumps instead of allocations, like Bazel's interned `RepositoryName`.
    name: Arc<str>,
    owner_repo_if_not_visible: Option<Arc<RepositoryName>>,
    did_you_mean_suffix: Arc<str>,
}

impl RepositoryName {
    pub fn main() -> Self {
        Self {
            name: Arc::from(""),
            owner_repo_if_not_visible: None,
            did_you_mean_suffix: Arc::from(""),
        }
    }

    pub fn bazel_tools() -> Self {
        Self {
            name: Arc::from("bazel_tools"),
            owner_repo_if_not_visible: None,
            did_you_mean_suffix: Arc::from(""),
        }
    }

    pub fn builtins() -> Self {
        Self {
            name: Arc::from("_builtins"),
            owner_repo_if_not_visible: None,
            did_you_mean_suffix: Arc::from(""),
        }
    }

    pub fn create(name: &str) -> Result<Self, LabelSyntaxError> {
        Self::validate(name)?;
        Ok(Self {
            name: Arc::from(name),
            owner_repo_if_not_visible: None,
            did_you_mean_suffix: Arc::from(""),
        })
    }

    pub fn create_unvalidated(name: impl Into<String>) -> Self {
        Self {
            name: Arc::from(name.into()),
            owner_repo_if_not_visible: None,
            did_you_mean_suffix: Arc::from(""),
        }
    }

    /// Creates a non-visible `RepositoryName` matching Bazel's `RepositoryMapping.get(name)`
    /// fallback when `owner_repo` is present (`@@[unknown repo '<name>' requested from @@<owner>]`).
    pub fn create_non_visible(
        apparent_name: impl Into<String>,
        owner_repo: &RepositoryName,
    ) -> Self {
        Self::create_unvalidated(apparent_name).to_non_visible(owner_repo.clone())
    }

    pub fn to_non_visible(&self, owner_repo: RepositoryName) -> Self {
        self.to_non_visible_with_suggestion(owner_repo, String::new())
    }

    pub fn to_non_visible_with_suggestion(
        &self,
        owner_repo: RepositoryName,
        did_you_mean_suffix: impl Into<String>,
    ) -> Self {
        Self {
            name: Arc::clone(&self.name),
            owner_repo_if_not_visible: Some(Arc::new(owner_repo)),
            did_you_mean_suffix: Arc::from(did_you_mean_suffix.into()),
        }
    }

    pub fn validate(name: &str) -> Result<(), LabelSyntaxError> {
        if name.is_empty() || name == "_builtins" {
            return Ok(());
        }
        if name == "." || name == ".." {
            return Err(LabelSyntaxError(format!(
                "invalid repository name '{name}': repo names are not allowed to be '{name}'"
            )));
        }
        let valid = name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'));
        if !valid {
            return Err(LabelSyntaxError(format!(
                "invalid repository name '{name}': repo names may contain only A-Z, a-z, 0-9, '-', '_', '.' and '+'"
            )));
        }
        Ok(())
    }

    pub fn is_apparent(name: &str) -> bool {
        !name.is_empty() && !name.contains('+')
    }

    pub fn is_visible(&self) -> bool {
        self.owner_repo_if_not_visible.is_none() && !self.name.starts_with("[unknown repo '")
    }

    pub fn owner_repo_if_not_visible(&self) -> Option<&RepositoryName> {
        self.owner_repo_if_not_visible.as_deref()
    }

    pub fn did_you_mean_suffix(&self) -> &str {
        &self.did_you_mean_suffix
    }

    pub fn is_main(&self) -> bool {
        self.name.is_empty() && self.is_visible()
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn name_with_at(&self) -> String {
        match &self.owner_repo_if_not_visible {
            None => format!("@@{}", self.name),
            Some(owner) => format!(
                "@@[unknown repo '{}' requested from {}{}]",
                self.name,
                owner.name_with_at(),
                self.did_you_mean_suffix
            ),
        }
    }

    pub fn canonical_form(&self) -> String {
        if self.is_main() {
            String::new()
        } else {
            self.name_with_at()
        }
    }

    /// Parses a `[unknown repo '<requested>' requested from @@<owner><dym>]` marker back into a
    /// structured non-visible `RepositoryName`.
    pub fn parse_unknown_repo_marker(raw: &str) -> Option<Self> {
        let rest = raw.strip_prefix("[unknown repo '")?.strip_suffix(']')?;
        let (requested, after_req) = rest.split_once("' requested from ")?;
        let (owner_at, dym) = match after_req.find(" (did you mean ") {
            Some(idx) => (&after_req[..idx], &after_req[idx..]),
            None => (after_req, ""),
        };
        let owner = if owner_at == "@@" {
            Self::main()
        } else {
            Self::create_unvalidated(owner_at.strip_prefix("@@").unwrap_or(owner_at))
        };
        Some(Self::create_unvalidated(requested).to_non_visible_with_suggestion(owner, dym))
    }

    /// If `!self.is_visible()`, returns Bazel's not-visible repository resolution message.
    pub fn not_visible_error_message(&self) -> Option<String> {
        if let Some(owner) = self.owner_repo_if_not_visible.as_deref() {
            let owner_display = if owner.is_main() {
                "main repository".to_string()
            } else {
                format!("repository '{}'", owner.canonical_form())
            };
            return Some(format!(
                "No repository visible as '@{}' from {owner_display}{}",
                self.name, self.did_you_mean_suffix
            ));
        }
        Self::parse_unknown_repo_marker(&self.name)?.not_visible_error_message()
    }

    pub fn workspace_root(&self, sibling_repository_layout: bool) -> String {
        if self.is_main() {
            String::new()
        } else if sibling_repository_layout {
            format!("../{}", self.name)
        } else {
            format!("external/{}", self.name)
        }
    }
}

impl fmt::Display for RepositoryName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical_form())
    }
}

/// Port of `SpellChecker.didYouMean` for apparent repository names.
pub fn did_you_mean_repo<'a>(input: &str, words: impl IntoIterator<Item = &'a str>) -> String {
    let mut best: Option<&'a str> = None;
    let mut best_distance = std::cmp::min(5, input.chars().count().div_ceil(2));
    if best_distance == 0 {
        return String::new();
    }
    let lower = input.to_lowercase();
    for cand in words {
        if let Some(d) =
            zel_util::spellcheck::edit_distance(&lower, &cand.to_lowercase(), best_distance - 1)
        {
            if d < best_distance {
                best_distance = d;
                best = Some(cand);
            }
        }
    }
    match best {
        Some(s) => format!(" (did you mean '{s}'?)"),
        None => String::new(),
    }
}

/// Maps apparent repository names (`@foo`) to canonical repository names (`@@foo+1.0`).
#[derive(Debug, Clone, Default)]
pub struct RepositoryMapping {
    /// Shared so cloning a mapping (analysis asks for the same owner's mapping per dependency
    /// edge) is a reference-count bump, not a copy of every entry.
    entries: Arc<HashMap<String, RepositoryName>>,
    /// Apparent names in `ImmutableMap` insertion order when known (sorted when unordered).
    order: Arc<Vec<String>>,
    owner_repo: RepositoryName,
    fallback: bool,
}

impl PartialEq for RepositoryMapping {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
            && self.owner_repo == other.owner_repo
            && self.fallback == other.fallback
    }
}
impl Eq for RepositoryMapping {}

impl RepositoryMapping {
    pub fn always_fallback() -> Self {
        Self {
            entries: Arc::default(),
            order: Arc::default(),
            owner_repo: RepositoryName::main(),
            fallback: true,
        }
    }

    pub fn new(entries: HashMap<String, RepositoryName>, owner_repo: RepositoryName) -> Self {
        let mut order: Vec<String> = entries.keys().cloned().collect();
        order.sort();
        Self {
            entries: Arc::new(entries),
            order: Arc::new(order),
            owner_repo,
            fallback: false,
        }
    }

    /// A mapping that remembers the iteration order of Bazel's `ImmutableMap` of entries.
    pub fn new_ordered(ordered: Vec<(String, RepositoryName)>, owner_repo: RepositoryName) -> Self {
        let mut order = Vec::with_capacity(ordered.len());
        let mut entries = HashMap::with_capacity(ordered.len());
        for (apparent, canonical) in ordered {
            if !entries.contains_key(&apparent) {
                order.push(apparent.clone());
            }
            entries.insert(apparent, canonical);
        }
        Self {
            entries: Arc::new(entries),
            order: Arc::new(order),
            owner_repo,
            fallback: false,
        }
    }

    /// The same entries seen from another owner repository; shares the entry tables.
    pub fn with_owner(&self, owner_repo: RepositoryName) -> Self {
        Self {
            owner_repo,
            ..self.clone()
        }
    }

    pub fn is_fallback(&self) -> bool {
        self.fallback
    }

    /// All `(apparent name, canonical repository)` entries (used to invert the mapping when
    /// printing labels in their display form).
    pub fn entries(&self) -> Box<dyn Iterator<Item = (&String, &RepositoryName)> + '_> {
        if self.order.len() == self.entries.len() && !self.order.is_empty() {
            Box::new(
                self.order
                    .iter()
                    .filter_map(move |k| self.entries.get_key_value(k)),
            )
        } else {
            Box::new(self.entries.iter())
        }
    }

    pub fn owner_repo(&self) -> &RepositoryName {
        &self.owner_repo
    }

    pub fn get(&self, apparent_name: &str) -> RepositoryName {
        if let Some(repo) = self.entries.get(apparent_name) {
            return repo.clone();
        }
        if apparent_name.is_empty() {
            return RepositoryName::main();
        }
        if self.fallback {
            return RepositoryName::create_unvalidated(apparent_name);
        }
        self.non_visible_for_unmapped(apparent_name)
    }

    /// Strict lookup matching `RepositoryMapping.get(String)` when `ownerRepo != null`:
    /// returns a non-visible `RepositoryName` (`is_visible() == false`) when `apparent_name` is
    /// absent from the mapping, even if `self.fallback` is set.
    pub fn get_strict(&self, apparent_name: &str) -> RepositoryName {
        if let Some(mapped) = self.entries.get(apparent_name) {
            return mapped.clone();
        }
        if apparent_name.is_empty() {
            return RepositoryName::main();
        }
        self.non_visible_for_unmapped(apparent_name)
    }

    fn non_visible_for_unmapped(&self, apparent_name: &str) -> RepositoryName {
        let suggestion = did_you_mean_repo(
            apparent_name,
            self.entries()
                .map(|(k, _)| k.as_str())
                .filter(|k| !k.is_empty()),
        );
        RepositoryName::create_unvalidated(apparent_name)
            .to_non_visible_with_suggestion(self.owner_repo.clone(), suggestion)
    }

    /// Suggests the closest visible apparent repository name (`SpellChecker.didYouMean`),
    /// walking entries in insertion order and keeping the first strictly closer candidate.
    pub fn did_you_mean(&self, requested: &str) -> String {
        let max_dist = std::cmp::min(5, requested.encode_utf16().count().div_ceil(2));
        if max_dist == 0 {
            return String::new();
        }
        let req_lower: Vec<char> = requested.chars().flat_map(char::to_lowercase).collect();
        let mut best_dist = max_dist + 1;
        let mut best: Option<&str> = None;
        for (cand, _) in self.entries() {
            if cand.is_empty() || cand == requested {
                continue;
            }
            let cand_lower: Vec<char> = cand.chars().flat_map(char::to_lowercase).collect();
            if req_lower.len().abs_diff(cand_lower.len()) >= best_dist {
                continue;
            }
            let d = levenshtein_bounded(&req_lower, &cand_lower, best_dist);
            if d < best_dist {
                best_dist = d;
                best = Some(cand.as_str());
            }
        }
        match best {
            Some(s) => format!(" (did you mean '{s}'?)"),
            None => String::new(),
        }
    }
}

fn levenshtein_bounded(a: &[char], b: &[char], limit: usize) -> usize {
    let m = b.len();
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut curr = vec![0; m + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        let mut row_min = curr[0];
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
            row_min = row_min.min(curr[j + 1]);
        }
        if row_min >= limit {
            return limit;
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[m]
}

/// Identifies a Bazel package (`RepositoryName` + package `PathFragment`), matching `PackageIdentifier.java`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageIdentifier {
    repository: RepositoryName,
    pkg_fragment: PathFragment,
}

impl PackageIdentifier {
    pub fn create(
        repository: RepositoryName,
        pkg_fragment: PathFragment,
    ) -> Result<Self, LabelSyntaxError> {
        if pkg_fragment.is_absolute() {
            return Err(LabelSyntaxError(format!(
                "invalid package name '{}': package names may not start with '/'",
                pkg_fragment
            )));
        }
        if let Err(msg) = validator::validate_package_name(pkg_fragment.path_string()) {
            return Err(LabelSyntaxError(format!(
                "invalid package name '{}': {}",
                pkg_fragment, msg
            )));
        }
        Ok(Self {
            repository,
            pkg_fragment,
        })
    }

    /// Constructs a `PackageIdentifier` without running `LabelValidator`, matching
    /// `PackageIdentifier.create(RepositoryName, PathFragment)` in Java.
    pub fn create_unvalidated(repository: RepositoryName, pkg_fragment: PathFragment) -> Self {
        Self {
            repository,
            pkg_fragment,
        }
    }

    pub fn create_in_main_repo(pkg: &str) -> Result<Self, LabelSyntaxError> {
        Self::create(RepositoryName::main(), PathFragment::create(pkg))
    }

    pub fn repository(&self) -> &RepositoryName {
        &self.repository
    }

    pub fn package_fragment(&self) -> &PathFragment {
        &self.pkg_fragment
    }

    pub fn canonical_form(&self) -> String {
        format!(
            "{}//{}",
            self.repository.canonical_form(),
            self.pkg_fragment
        )
    }

    /// `PackageIdentifier.getDisplayForm` without leading `//` for main-repo packages.
    pub fn display_without_slashes(&self) -> String {
        if self.repository.is_main() {
            self.pkg_fragment.path_string().to_string()
        } else {
            self.canonical_form()
        }
    }
}

/// Error returned by [`RelativePackageNameResolver::resolve`], matching
/// `com.google.devtools.build.lib.packages.InvalidPackageNameException`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidPackageNameError {
    package_id: PackageIdentifier,
    message: String,
}

impl InvalidPackageNameError {
    pub fn new(package_id: PackageIdentifier, message: impl Into<String>) -> Self {
        Self {
            package_id,
            message: message.into(),
        }
    }

    pub fn package_identifier(&self) -> &PackageIdentifier {
        &self.package_id
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for InvalidPackageNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid package name '{}': {}",
            self.package_id.display_without_slashes(),
            self.message
        )
    }
}

impl std::error::Error for InvalidPackageNameError {}

/// Resolves relative package names against a base `offset` and optional `BUILD`-stripping flag,
/// matching `com.google.devtools.build.lib.packages.RelativePackageNameResolver`.
#[derive(Debug, Clone)]
pub struct RelativePackageNameResolver {
    offset: PathFragment,
    discard_build: bool,
    policy: OsPathPolicy,
}

impl RelativePackageNameResolver {
    pub fn new(offset: PathFragment, discard_build: bool) -> Result<Self, String> {
        Self::new_for_os(offset, discard_build, OsPathPolicy::host())
    }

    pub fn new_for_os(
        offset: PathFragment,
        discard_build: bool,
        policy: OsPathPolicy,
    ) -> Result<Self, String> {
        if offset.contains_uplevel_references() {
            return Err(format!(
                "offset may not contain uplevel references: '{offset}'"
            ));
        }
        Ok(Self {
            offset,
            discard_build,
            policy,
        })
    }

    pub fn resolve(&self, pkg: &str) -> Result<String, InvalidPackageNameError> {
        let mut raw = pkg;
        let mut is_absolute = false;
        if let Some(stripped) = raw.strip_prefix("//") {
            raw = stripped;
            is_absolute = true;
        } else if raw.starts_with('/') {
            let unval_id = PackageIdentifier::create_unvalidated(
                RepositoryName::main(),
                PathFragment::create_for_os(raw, self.policy),
            );
            return Err(InvalidPackageNameError::new(
                unval_id,
                "package names may not start with '/'",
            ));
        }

        let mut pkg_frag = PathFragment::create_for_os(raw, self.policy);
        if self.discard_build && pkg_frag.base_name() == "BUILD" {
            if let Some(parent) = pkg_frag.parent_directory() {
                pkg_frag = parent;
            }
        }
        if !is_absolute {
            pkg_frag = self
                .offset
                .get_relative_for_os(pkg_frag.path_string(), self.policy);
        }
        if pkg_frag.contains_uplevel_references() {
            let unval_id = PackageIdentifier::create_unvalidated(RepositoryName::main(), pkg_frag);
            return Err(InvalidPackageNameError::new(
                unval_id,
                "package name contains too many '..' segments",
            ));
        }
        Ok(pkg_frag.path_string().to_string())
    }
}

impl fmt::Display for PackageIdentifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.canonical_form())
    }
}

/// `LabelParser.Parts`: the syntactic decomposition of a raw label string (`Parts.parse`), validated
/// (repo name, package name, target name) in the same order as `validateAndCreate`.
struct LabelParts {
    repo: Option<String>,
    repo_is_canonical: bool,
    pkg_is_absolute: bool,
    pkg: String,
    pkg_ends_with_triple_dots: bool,
    target: String,
}

impl LabelParts {
    fn parse(raw: &str) -> Result<Self, LabelSyntaxError> {
        let repo_is_canonical = raw.starts_with("@@");
        let double_slash = raw.find("//");
        let repo: Option<String>;
        let start_of_package: usize;
        let pkg_is_absolute: bool;
        if raw.starts_with('@') {
            match double_slash {
                None => {
                    let repo = raw[if repo_is_canonical { 2 } else { 1 }..].to_string();
                    return Self::validate_and_create(
                        Some(repo.clone()),
                        repo_is_canonical,
                        true,
                        "",
                        false,
                        &repo,
                    );
                }
                Some(d) => {
                    repo = Some(raw[if repo_is_canonical { 2 } else { 1 }..d].to_string());
                    start_of_package = d + 2;
                    pkg_is_absolute = true;
                }
            }
        } else {
            pkg_is_absolute = double_slash == Some(0);
            start_of_package = if double_slash == Some(0) { 2 } else { 0 };
            repo = None;
        }
        let colon = raw[start_of_package..]
            .find(':')
            .map(|i| i + start_of_package);
        let raw_pkg = &raw[start_of_package..colon.unwrap_or(raw.len())];
        let dots = raw_pkg.ends_with("/...") || raw_pkg == "...";
        let strip = |p: &str| -> String {
            if let Some(x) = p.strip_suffix("/...") {
                x.to_string()
            } else if p == "..." {
                String::new()
            } else {
                p.to_string()
            }
        };
        let (pkg, target) = if colon.is_none() && dots {
            (strip(raw_pkg), String::new())
        } else if colon.is_none() && !pkg_is_absolute {
            (String::new(), raw[start_of_package..].to_string())
        } else {
            let pkg = strip(raw_pkg);
            let target = match colon {
                Some(c) => raw[c + 1..].to_string(),
                None => pkg[pkg.rfind('/').map(|i| i + 1).unwrap_or(0)..].to_string(),
            };
            (pkg, target)
        };
        Self::validate_and_create(
            repo,
            repo_is_canonical,
            pkg_is_absolute,
            &pkg,
            dots,
            &target,
        )
        .map(|mut p| {
            p.pkg_is_absolute = pkg_is_absolute;
            p
        })
    }

    fn validate_and_create(
        repo: Option<String>,
        repo_is_canonical: bool,
        pkg_is_absolute: bool,
        pkg: &str,
        dots: bool,
        target: &str,
    ) -> Result<Self, LabelSyntaxError> {
        if let Some(r) = &repo {
            RepositoryName::validate(r)?;
        }
        let perhaps = if pkg.ends_with(&format!("/{target}")) {
            format!(" (perhaps you meant \":{target}\"?)")
        } else {
            String::new()
        };
        if let Err(err) = validator::validate_package_name(pkg) {
            return Err(LabelSyntaxError(format!(
                "invalid package name '{pkg}': {err}{perhaps}"
            )));
        }
        let mut target = target.to_string();
        if !(dots && target.is_empty()) {
            if let Err(err) = validator::validate_target_name(&target) {
                return Err(LabelSyntaxError(format!(
                    "invalid target name '{target}': {err}{perhaps}"
                )));
            }
            if let Some(t) = target.strip_suffix("/.") {
                target = t.to_string();
            }
        }
        Ok(Self {
            repo,
            repo_is_canonical,
            pkg_is_absolute,
            pkg: pkg.to_string(),
            pkg_ends_with_triple_dots: dots,
            target,
        })
    }
}

/// Validates like `PackageIdentifier.parse` (`[@repo]//pkg` or `pkg`; errors as `LabelSyntaxException`).
pub fn validate_package_identifier(input: &str) -> Result<(), LabelSyntaxError> {
    if input.contains(':') {
        return Err(LabelSyntaxError(format!(
            "invalid package identifier '{input}': contains ':'"
        )));
    }
    LabelParts::parse(&format!("{input}:dummy_target")).map(|_| ())
}

/// A parsed Bazel target label (`@@repo//pkg:target`), matching `Label.java`.
#[derive(Debug, Clone)]
pub struct Label {
    // One shared allocation: a `Label` is stored in every dependency edge, provider value and
    // cache key, so keeping the handle small (and clones a single refcount bump) matters more
    // than saving the indirection.
    inner: Arc<LabelInner>,
    unambiguous_display: bool,
}

#[derive(Debug)]
struct LabelInner {
    package_identifier: PackageIdentifier,
    name: Arc<str>,
}

impl PartialEq for Label {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
            || (self.inner.package_identifier == other.inner.package_identifier
                && self.inner.name == other.inner.name)
    }
}
impl Eq for Label {}
impl PartialOrd for Label {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Label {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if Arc::ptr_eq(&self.inner, &other.inner) {
            return std::cmp::Ordering::Equal;
        }
        (&self.inner.package_identifier, &self.inner.name)
            .cmp(&(&other.inner.package_identifier, &other.inner.name))
    }
}
impl std::hash::Hash for Label {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.inner.package_identifier, state);
        std::hash::Hash::hash(&self.inner.name, state);
    }
}

/// A `Copy` handle to a [`Label`] interned in the process-wide label table (Bazel's interned
/// `Label`). Equal ids mean equal labels (`Label`'s `Eq`, which ignores the display flag), and
/// hashing or comparing an id never touches the strings. Ids are not ordered: sort by the label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LabelId(zel_util::interner::InternId<Label>);

/// A `Copy` handle to an interned [`PackageIdentifier`]; see [`LabelId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PackageId(zel_util::interner::InternId<PackageIdentifier>);

fn label_interner() -> &'static zel_util::interner::Interner<Label> {
    static T: std::sync::OnceLock<zel_util::interner::Interner<Label>> = std::sync::OnceLock::new();
    T.get_or_init(zel_util::interner::Interner::new)
}

fn package_interner() -> &'static zel_util::interner::Interner<PackageIdentifier> {
    static T: std::sync::OnceLock<zel_util::interner::Interner<PackageIdentifier>> =
        std::sync::OnceLock::new();
    T.get_or_init(zel_util::interner::Interner::new)
}

impl LabelId {
    /// The interned label, always with the display-only `unambiguous_display` flag cleared.
    /// Cheap: `Label` clones share their strings.
    pub fn label(self) -> Label {
        (*label_interner().get(self.0)).clone()
    }
}

impl PackageId {
    pub fn package_identifier(self) -> PackageIdentifier {
        (*package_interner().get(self.0)).clone()
    }
}

impl PackageIdentifier {
    /// Interns this package identifier in the shared table.
    pub fn intern(&self) -> PackageId {
        PackageId(package_interner().intern(self))
    }
}

impl Label {
    /// Interns this label in the shared table. Thread-safe.
    ///
    /// `Label` equality ignores the display-only `unambiguous_display` flag, so the table stores
    /// the label with the flag cleared; otherwise [`LabelId::label`] would return whichever
    /// variant happened to be interned first. Callers that need the flag re-apply it with
    /// [`Label::with_unambiguous_display`].
    pub fn intern(&self) -> LabelId {
        if self.unambiguous_display {
            let mut plain = self.clone();
            plain.unambiguous_display = false;
            LabelId(label_interner().intern(&plain))
        } else {
            LabelId(label_interner().intern(self))
        }
    }

    pub fn create(pkg: PackageIdentifier, name: &str) -> Result<Self, LabelSyntaxError> {
        if let Err(msg) = validator::validate_target_name(name) {
            return Err(LabelSyntaxError(format!(
                "invalid target name '{name}': {msg}"
            )));
        }
        Ok(Self {
            inner: Arc::new(LabelInner {
                package_identifier: pkg,
                name: Arc::from(name),
            }),
            unambiguous_display: false,
        })
    }

    pub fn with_unambiguous_display(mut self) -> Self {
        self.unambiguous_display = true;
        self
    }

    /// Parses an absolute label (`//pkg:target`, `@repo//pkg:target`, `@@repo//pkg`, `@repo`).
    pub fn parse_canonical(raw: &str) -> Result<Self, LabelSyntaxError> {
        Self::parse_with_repo_mapping(raw, &RepositoryMapping::always_fallback())
    }

    pub fn parse_with_repo_mapping(
        raw: &str,
        repo_mapping: &RepositoryMapping,
    ) -> Result<Self, LabelSyntaxError> {
        let parts = LabelParts::parse(raw)?;
        if parts.pkg_ends_with_triple_dots {
            return Err(LabelSyntaxError(format!(
                "invalid label '{raw}': package name cannot contain '...'"
            )));
        }
        if !parts.pkg_is_absolute {
            return Err(LabelSyntaxError(format!(
                "invalid label '{raw}': absolute label must begin with '@' or '//'"
            )));
        }
        let pkg_ctx =
            PackageIdentifier::create(repo_mapping.owner_repo().clone(), PathFragment::empty())?;
        Self::parse_with_package_context(raw, &pkg_ctx, repo_mapping)
    }

    /// Parses a label relative to `package_ctx` (`Label.parseWithPackageContext`).
    pub fn parse_with_package_context(
        raw: &str,
        package_ctx: &PackageIdentifier,
        repo_mapping: &RepositoryMapping,
    ) -> Result<Self, LabelSyntaxError> {
        let parts = LabelParts::parse(raw)?;
        if parts.pkg_ends_with_triple_dots {
            return Err(LabelSyntaxError(format!(
                "invalid label '{raw}': package name cannot contain '...'"
            )));
        }
        if !parts.pkg.is_empty() && !parts.pkg_is_absolute {
            return Err(LabelSyntaxError(format!(
                "invalid label '{raw}': absolute label must begin with '@' or '//'"
            )));
        }
        let repo = match parts.repo.as_deref() {
            None => {
                if parts.pkg_is_absolute
                    && matches!(parts.pkg.as_str(), "conditions" | "visibility")
                {
                    RepositoryName::main()
                } else {
                    package_ctx.repository().clone()
                }
            }
            Some(r) if parts.repo_is_canonical => {
                if r.starts_with("[unknown repo ") {
                    RepositoryName::parse_unknown_repo_marker(r)
                        .unwrap_or_else(|| RepositoryName::create_unvalidated(r))
                } else {
                    RepositoryName::create(r)?
                }
            }
            Some(r) => repo_mapping.get(r),
        };
        let pkg_fragment = if parts.pkg_is_absolute {
            PathFragment::create(&parts.pkg)
        } else {
            package_ctx.package_fragment().clone()
        };
        let pkg = PackageIdentifier::create(repo, pkg_fragment)?;
        Self::create(pkg, &parts.target)
    }

    pub fn package_identifier(&self) -> &PackageIdentifier {
        &self.inner.package_identifier
    }

    pub fn package_name(&self) -> &str {
        self.inner
            .package_identifier
            .package_fragment()
            .path_string()
    }

    pub fn repository(&self) -> &RepositoryName {
        self.inner.package_identifier.repository()
    }

    pub fn workspace_root(&self, sibling_repository_layout: bool) -> String {
        self.repository().workspace_root(sibling_repository_layout)
    }

    pub fn name(&self) -> &str {
        &self.inner.name
    }

    pub fn canonical_form(&self) -> String {
        if self.unambiguous_display {
            self.unambiguous_canonical_form()
        } else {
            format!(
                "{}:{}",
                self.inner.package_identifier.canonical_form(),
                self.inner.name
            )
        }
    }

    pub fn unambiguous_canonical_form(&self) -> String {
        let repo_prefix = if self.repository().is_main() {
            "@@".to_string()
        } else {
            self.repository().name_with_at()
        };
        format!("{repo_prefix}//{}:{}", self.package_name(), self.inner.name)
    }

    pub fn shorthand_form(&self) -> String {
        let pkg = self.package_name();
        let last_seg = pkg.rsplit('/').next().unwrap_or(pkg);
        if !pkg.is_empty() && last_seg == &*self.inner.name {
            self.inner.package_identifier.canonical_form()
        } else {
            self.canonical_form()
        }
    }
}

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical_form())
    }
}

/// Target pattern kinds matching `com.google.devtools.build.lib.cmdline.TargetPattern`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetPattern {
    /// A bare path such as `foo/bar/baz` (no colon, not `//`-prefixed), interpreted as a
    /// file/target by looking up the enclosing package (`InterpretPathAsTarget`). `path` is the
    /// path relative to the workspace root (the client's relative directory already applied).
    PathAsTarget { original: String, path: String },
    /// A single target, e.g. `//foo/bar:baz`.
    SingleTarget(Label),
    /// All targets in a package: `//foo/bar:all` (rules only) or `:*` / `:all-targets`.
    TargetsInPackage {
        package: PackageIdentifier,
        include_files: bool,
    },
    /// All targets recursively below a directory: `//foo/...` (rules only) or `//foo/...:*`.
    TargetsBelowDirectory {
        directory: PackageIdentifier,
        include_files: bool,
    },
}

/// Port of `LabelParser.Parts`.
struct Parts {
    repo: Option<String>,
    repo_is_canonical: bool,
    pkg_is_absolute: bool,
    pkg: String,
    pkg_ends_with_triple_dots: bool,
    target: String,
}

fn strip_trailing_triple_dots(pkg: &str) -> String {
    if let Some(p) = pkg.strip_suffix("/...") {
        p.to_string()
    } else if pkg == "..." {
        String::new()
    } else {
        pkg.to_string()
    }
}

fn perhaps_you_meant(pkg: &str, target: &str) -> String {
    if pkg.ends_with(&format!("/{target}")) {
        format!(" (perhaps you meant \":{target}\"?)")
    } else {
        String::new()
    }
}

impl Parts {
    fn parse(raw: &str) -> Result<Self, LabelSyntaxError> {
        let repo_is_canonical = raw.starts_with("@@");
        let double_slash = raw.find("//");
        let repo: Option<String>;
        let start_of_package: usize;
        let pkg_is_absolute: bool;
        if raw.starts_with('@') {
            let skip = if repo_is_canonical { 2 } else { 1 };
            match double_slash {
                None => {
                    let r = raw[skip..].to_string();
                    return Self::validate_and_create(
                        Some(r.clone()),
                        repo_is_canonical,
                        true,
                        String::new(),
                        false,
                        r,
                    );
                }
                Some(ds) => {
                    repo = Some(raw[skip..ds].to_string());
                    start_of_package = ds + 2;
                    pkg_is_absolute = true;
                }
            }
        } else {
            pkg_is_absolute = double_slash == Some(0);
            start_of_package = if pkg_is_absolute { 2 } else { 0 };
            repo = None;
        }
        let colon = raw[start_of_package..]
            .find(':')
            .map(|i| i + start_of_package);
        let raw_pkg = &raw[start_of_package..colon.unwrap_or(raw.len())];
        let ends_dots = raw_pkg.ends_with("/...") || raw_pkg == "...";
        let (pkg, target);
        if colon.is_none() && ends_dots {
            pkg = strip_trailing_triple_dots(raw_pkg);
            target = String::new();
        } else if colon.is_none() && !pkg_is_absolute {
            pkg = String::new();
            target = raw[start_of_package..].to_string();
        } else {
            pkg = strip_trailing_triple_dots(raw_pkg);
            target = match colon {
                Some(c) => raw[c + 1..].to_string(),
                None => pkg.rsplit('/').next().unwrap_or("").to_string(),
            };
        }
        Self::validate_and_create(
            repo,
            repo_is_canonical,
            pkg_is_absolute,
            pkg,
            ends_dots,
            target,
        )
    }

    fn validate_and_create(
        repo: Option<String>,
        repo_is_canonical: bool,
        pkg_is_absolute: bool,
        pkg: String,
        pkg_ends_with_triple_dots: bool,
        target: String,
    ) -> Result<Self, LabelSyntaxError> {
        if let Some(r) = &repo {
            RepositoryName::validate(r)?;
        }
        if let Err(e) = validator::validate_package_name(&pkg) {
            return Err(LabelSyntaxError(format!(
                "invalid package name '{pkg}': {e}{}",
                perhaps_you_meant(&pkg, &target)
            )));
        }
        let mut target = target;
        if !(pkg_ends_with_triple_dots && target.is_empty()) {
            if let Err(e) = validator::validate_target_name(&target) {
                return Err(LabelSyntaxError(format!(
                    "invalid target name '{target}': {e}{}",
                    perhaps_you_meant(&pkg, &target)
                )));
            }
            if let Some(t) = target.strip_suffix("/.") {
                target = t.to_string();
            }
        }
        Ok(Self {
            repo,
            repo_is_canonical,
            pkg_is_absolute,
            pkg,
            pkg_ends_with_triple_dots,
            target,
        })
    }
}

impl TargetPattern {
    /// Parses `raw` against the main repository, relative to `relative_dir` (the client's working
    /// directory relative to the workspace root), with no repository mapping.
    pub fn parse(raw: &str, relative_dir: &PathFragment) -> Result<Self, LabelSyntaxError> {
        Self::parse_with(
            raw,
            relative_dir,
            &RepositoryName::main(),
            &RepositoryMapping::always_fallback(),
        )
    }

    /// Port of `TargetPattern.Parser.parse`.
    pub fn parse_with(
        raw: &str,
        relative_dir: &PathFragment,
        current_repo: &RepositoryName,
        mapping: &RepositoryMapping,
    ) -> Result<Self, LabelSyntaxError> {
        let parts = Parts::parse(raw).map_err(|e| LabelSyntaxError(e.0))?;
        let has_colon = raw.contains(':');
        // `foo/bar/baz` is treated as a file path.
        if !parts.pkg_is_absolute
            && current_repo.is_main()
            && parts.pkg.is_empty()
            && !parts.pkg_ends_with_triple_dots
            && !has_colon
        {
            let path = if cfg!(windows) {
                relative_dir
                    .get_relative_str(&parts.target)
                    .path_string()
                    .to_string()
            } else {
                join_unix_relative_path(relative_dir.path_string(), &parts.target)
            };
            return Ok(Self::PathAsTarget {
                original: raw.to_string(),
                path,
            });
        }
        let repo = match &parts.repo {
            None => current_repo.clone(),
            Some(r) if parts.repo_is_canonical => {
                if r.starts_with("[unknown repo ") {
                    RepositoryName::parse_unknown_repo_marker(r)
                        .unwrap_or_else(|| RepositoryName::create_unvalidated(r.clone()))
                } else {
                    RepositoryName::create(r)?
                }
            }
            Some(r) => mapping.get(r),
        };
        let pkg_fragment = if parts.pkg_is_absolute {
            PathFragment::create(&parts.pkg)
        } else {
            relative_dir.get_relative_str(&parts.pkg)
        };
        let package = PackageIdentifier::create(repo, pkg_fragment)?;
        if parts.pkg_ends_with_triple_dots {
            return match parts.target.as_str() {
                "" | "all" => Ok(Self::TargetsBelowDirectory {
                    directory: package,
                    include_files: false,
                }),
                "*" | "all-targets" => Ok(Self::TargetsBelowDirectory {
                    directory: package,
                    include_files: true,
                }),
                _ => Err(LabelSyntaxError(format!(
                    "Invalid target pattern {raw}: '...' can only be used with wildcard targets"
                ))),
            };
        }
        if has_colon && parts.target == "all" {
            return Ok(Self::TargetsInPackage {
                package,
                include_files: false,
            });
        }
        if has_colon && (parts.target == "*" || parts.target == "all-targets") {
            return Ok(Self::TargetsInPackage {
                package,
                include_files: true,
            });
        }
        let label = Label::create(package, &parts.target).map_err(|e| {
            LabelSyntaxError(format!("invalid target name: '{}'; {}", parts.target, e.0))
        })?;
        Ok(Self::SingleTarget(label))
    }
}

fn join_unix_relative_path(base: &str, rel: &str) -> String {
    let combined = if base.is_empty() || rel.starts_with('/') {
        rel.to_string()
    } else {
        format!("{base}/{rel}")
    };
    let is_abs = combined.starts_with('/');
    let mut segs: Vec<&str> = Vec::new();
    for seg in combined.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = segs.last() {
                if last != ".." {
                    segs.pop();
                    continue;
                }
            }
            if !is_abs {
                segs.push("..");
            }
        } else {
            segs.push(seg);
        }
    }
    if is_abs {
        format!("/{}", segs.join("/"))
    } else {
        segs.join("/")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternSign {
    Positive,
    Negative,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedTargetPattern {
    pub sign: PatternSign,
    pub pattern: TargetPattern,
}

impl SignedTargetPattern {
    pub fn parse(raw: &str, relative_dir: &PathFragment) -> Result<Self, LabelSyntaxError> {
        Self::parse_with(
            raw,
            relative_dir,
            &RepositoryName::main(),
            &RepositoryMapping::always_fallback(),
        )
    }

    /// Port of `SignedTargetPattern.parse`: a leading `-` negates the pattern.
    pub fn parse_with(
        raw: &str,
        relative_dir: &PathFragment,
        current_repo: &RepositoryName,
        mapping: &RepositoryMapping,
    ) -> Result<Self, LabelSyntaxError> {
        match raw.strip_prefix('-') {
            Some(rest) => Ok(Self {
                sign: PatternSign::Negative,
                pattern: TargetPattern::parse_with(rest, relative_dir, current_repo, mapping)?,
            }),
            None => Ok(Self {
                sign: PatternSign::Positive,
                pattern: TargetPattern::parse_with(raw, relative_dir, current_repo, mapping)?,
            }),
        }
    }
}

/// Reads target patterns from the command line and/or `--target_pattern_file`
/// (`TargetPatternsHelper.readFrom`, without the `--target_query` variants).
///
/// `cwd` is the client's working directory used to resolve a relative pattern file.
pub fn read_target_patterns(
    residue: &[String],
    target_pattern_file: &str,
    cwd: &std::path::Path,
) -> Result<Vec<String>, String> {
    if target_pattern_file.is_empty() {
        return Ok(residue.to_vec());
    }
    if !residue.is_empty() {
        return Err(
            "Command-line target pattern and --target_pattern_file cannot both be specified"
                .to_string(),
        );
    }
    let path = cwd.join(target_pattern_file);
    let bytes = std::fs::read(&path).map_err(|e| {
        format!(
            "I/O error reading from {}: [unix_jni.cc:382] {} ({})",
            path.display(),
            path.display(),
            io_error_message(&e)
        )
    })?;
    // ISO-8859-1: bytes map 1:1 to chars.
    let text: String = bytes.iter().map(|&b| b as char).collect();
    Ok(text
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

fn io_error_message(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "No such file or directory".to_string(),
        std::io::ErrorKind::PermissionDenied => "Permission denied".to_string(),
        _ => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn interned_ids_follow_label_equality() {
        use super::Label;
        let a = Label::parse_canonical("//x/y:z").unwrap();
        let b = Label::parse_canonical("//x/y:z")
            .unwrap()
            .with_unambiguous_display();
        let c = Label::parse_canonical("//x/y:w").unwrap();
        assert_eq!(a.intern(), b.intern());
        assert_ne!(a.intern(), c.intern());
        // The display flag never depends on interning order.
        assert!(!b.intern().label().unambiguous_display);
        assert!(!a.intern().label().unambiguous_display);
        assert_eq!(c.intern().label(), c);
        assert_eq!(
            a.package_identifier().intern(),
            c.package_identifier().intern()
        );
        assert_eq!(
            a.package_identifier().intern().package_identifier(),
            *a.package_identifier()
        );
    }

    use super::*;

    #[test]
    fn test_label_parsing_and_shorthand() {
        let l1 = Label::parse_canonical("//src/main/java:bazel").unwrap();
        assert_eq!(l1.package_name(), "src/main/java");
        assert_eq!(l1.name(), "bazel");
        assert_eq!(l1.canonical_form(), "//src/main/java:bazel");

        let l2 = Label::parse_canonical("//src/tools/singlejar").unwrap();
        assert_eq!(l2.package_name(), "src/tools/singlejar");
        assert_eq!(l2.name(), "singlejar");
        assert_eq!(l2.canonical_form(), "//src/tools/singlejar:singlejar");
        assert_eq!(l2.shorthand_form(), "//src/tools/singlejar");

        let l3 = Label::parse_canonical("@rules_rs//rs:rust_binary.bzl").unwrap();
        assert_eq!(l3.repository().name(), "rules_rs");
        assert_eq!(l3.package_name(), "rs");
        assert_eq!(l3.name(), "rust_binary.bzl");
        assert_eq!(l3.canonical_form(), "@@rules_rs//rs:rust_binary.bzl");
    }

    #[test]
    fn test_label_validation_errors() {
        assert!(Label::parse_canonical("//foo//bar:baz").is_err());
        assert!(Label::parse_canonical("//foo/..:baz").is_err());
        assert!(Label::parse_canonical("//foo:../baz").is_err());
        assert!(Label::parse_canonical("//foo:bar/").is_err());
    }

    fn pat(raw: &str, rel: &str) -> Result<TargetPattern, String> {
        TargetPattern::parse(raw, &PathFragment::create(rel)).map_err(|e| e.0)
    }

    fn pkg(p: &str) -> PackageIdentifier {
        PackageIdentifier::create_in_main_repo(p).unwrap()
    }

    #[test]
    fn test_target_patterns() {
        let rel = PathFragment::empty();
        let p1 = TargetPattern::parse("//src/test/...", &rel).unwrap();
        assert_eq!(
            p1,
            TargetPattern::TargetsBelowDirectory {
                directory: pkg("src/test"),
                include_files: false,
            }
        );
        let p2 = SignedTargetPattern::parse("-//src/test/shell:all", &rel).unwrap();
        assert_eq!(p2.sign, PatternSign::Negative);
    }

    #[test]
    fn pattern_forms() {
        use TargetPattern::*;
        let single = |l: &str| SingleTarget(Label::parse_canonical(l).unwrap());
        assert_eq!(pat("//foo:bar", "").unwrap(), single("//foo:bar"));
        assert_eq!(pat("//foo/bar", "").unwrap(), single("//foo/bar:bar"));
        assert_eq!(
            pat("//foo:all", "").unwrap(),
            TargetsInPackage {
                package: pkg("foo"),
                include_files: false
            }
        );
        assert_eq!(
            pat("//foo:*", "").unwrap(),
            TargetsInPackage {
                package: pkg("foo"),
                include_files: true
            }
        );
        assert_eq!(
            pat("//foo:all-targets", "").unwrap(),
            TargetsInPackage {
                package: pkg("foo"),
                include_files: true
            }
        );
        assert_eq!(
            pat("//:all", "").unwrap(),
            TargetsInPackage {
                package: pkg(""),
                include_files: false
            }
        );
        assert_eq!(
            pat("//...", "").unwrap(),
            TargetsBelowDirectory {
                directory: pkg(""),
                include_files: false
            }
        );
        assert_eq!(
            pat("//...:all", "").unwrap(),
            TargetsBelowDirectory {
                directory: pkg(""),
                include_files: false
            }
        );
        assert_eq!(
            pat("//...:*", "").unwrap(),
            TargetsBelowDirectory {
                directory: pkg(""),
                include_files: true
            }
        );
        assert_eq!(
            pat("//foo/...:all-targets", "").unwrap(),
            TargetsBelowDirectory {
                directory: pkg("foo"),
                include_files: true
            }
        );
        // A package that happens to be named `all` is still a package.
        assert_eq!(pat("//foo/all", "").unwrap(), single("//foo/all:all"));
        // `...` needs a wildcard target.
        assert_eq!(
            pat("//foo/...:bar", "").unwrap_err(),
            "Invalid target pattern //foo/...:bar: '...' can only be used with wildcard targets"
        );
    }

    #[test]
    fn relative_patterns_use_client_directory() {
        use TargetPattern::*;
        let single = |l: &str| SingleTarget(Label::parse_canonical(l).unwrap());
        assert_eq!(pat(":util", "src/core").unwrap(), single("//src/core:util"));
        assert_eq!(
            pat("sub:x", "src/core").unwrap(),
            single("//src/core/sub:x")
        );
        assert_eq!(pat("sub/x:y", "a").unwrap(), single("//a/sub/x:y"));
        assert_eq!(
            pat("...", "src/core").unwrap(),
            TargetsBelowDirectory {
                directory: pkg("src/core"),
                include_files: false
            }
        );
        assert_eq!(
            pat("sub/...", "src/core").unwrap(),
            TargetsBelowDirectory {
                directory: pkg("src/core/sub"),
                include_files: false
            }
        );
        assert_eq!(
            pat(":all", "src/core").unwrap(),
            TargetsInPackage {
                package: pkg("src/core"),
                include_files: false
            }
        );
        assert_eq!(
            pat("...:*", "x").unwrap(),
            TargetsBelowDirectory {
                directory: pkg("x"),
                include_files: true
            }
        );
        // Absolute patterns ignore the client directory.
        assert_eq!(pat("//top:t", "src/core").unwrap(), single("//top:t"));
        // Bare paths are interpreted as files/targets.
        assert_eq!(
            pat("foo/bar.cc", "src").unwrap(),
            PathAsTarget {
                original: "foo/bar.cc".into(),
                path: "src/foo/bar.cc".into()
            }
        );
        assert_eq!(
            pat("foo", "").unwrap(),
            PathAsTarget {
                original: "foo".into(),
                path: "foo".into()
            }
        );
    }

    #[test]
    fn external_repo_patterns() {
        use TargetPattern::*;
        let mut entries = HashMap::new();
        entries.insert(
            "rules_rs".to_string(),
            RepositoryName::create("rules_rs+1.0").unwrap(),
        );
        let mapping = RepositoryMapping::new(entries, RepositoryName::main());
        let parse = |raw: &str| {
            TargetPattern::parse_with(
                raw,
                &PathFragment::empty(),
                &RepositoryName::main(),
                &mapping,
            )
            .map_err(|e| e.0)
        };
        let ext = |p: &str| {
            PackageIdentifier::create(
                RepositoryName::create("rules_rs+1.0").unwrap(),
                PathFragment::create(p),
            )
            .unwrap()
        };
        assert_eq!(
            parse("@rules_rs//...").unwrap(),
            TargetsBelowDirectory {
                directory: ext(""),
                include_files: false
            }
        );
        assert_eq!(
            parse("@rules_rs//src:all").unwrap(),
            TargetsInPackage {
                package: ext("src"),
                include_files: false
            }
        );
        assert_eq!(
            parse("@rules_rs//:*").unwrap(),
            TargetsInPackage {
                package: ext(""),
                include_files: true
            }
        );
        assert_eq!(
            parse("@@rules_rs+1.0//src/...").unwrap(),
            TargetsBelowDirectory {
                directory: ext("src"),
                include_files: false
            }
        );
        assert_eq!(
            parse("@rules_rs//a:b").unwrap(),
            SingleTarget(Label::create(ext("a"), "b").unwrap())
        );
        assert_eq!(
            parse("@rules_rs").unwrap(),
            SingleTarget(Label::create(ext(""), "rules_rs").unwrap())
        );
        // Unmapped apparent names pass through.
        assert!(matches!(
            parse("@other//x:y").unwrap(),
            SingleTarget(l) if l.repository().name() == "other"
        ));
    }

    #[test]
    fn pattern_syntax_errors() {
        assert_eq!(
            pat("//foo//bar", "").unwrap_err(),
            "invalid package name 'foo//bar': package names may not contain '//' path separators (perhaps you meant \":bar\"?)"
        );
        assert!(pat("//foo:bar baz/../x", "")
            .unwrap_err()
            .starts_with("invalid target name 'bar baz/../x':"));
        assert!(pat("//foo:", "")
            .unwrap_err()
            .starts_with("invalid target name '':"));
        assert!(pat("//foo/..:x", "")
            .unwrap_err()
            .starts_with("invalid package name 'foo/..':"));
        assert!(pat(":/abs", "")
            .unwrap_err()
            .contains("target names may not start with '/'"));
        // perhaps-you-meant
        let e = pat("//foo/bar:bar/", "").unwrap_err();
        assert!(e.starts_with("invalid target name 'bar/':"), "{e}");
    }

    #[test]
    fn signed_patterns() {
        let rel = PathFragment::empty();
        let neg = SignedTargetPattern::parse("-//a/...", &rel).unwrap();
        assert_eq!(neg.sign, PatternSign::Negative);
        assert_eq!(
            neg.pattern,
            TargetPattern::TargetsBelowDirectory {
                directory: pkg("a"),
                include_files: false
            }
        );
        let pos = SignedTargetPattern::parse("//a:b", &rel).unwrap();
        assert_eq!(pos.sign, PatternSign::Positive);
        // Bazel has no `+` prefix.
        assert!(SignedTargetPattern::parse("+//a:b", &rel).is_err());
        // Negative relative pattern uses the client directory.
        let n = SignedTargetPattern::parse("-:t", &PathFragment::create("x")).unwrap();
        assert!(
            matches!(n.pattern, TargetPattern::SingleTarget(l) if l.canonical_form() == "//x:t")
        );
    }

    #[test]
    fn target_pattern_file() {
        let dir = std::env::temp_dir().join(format!("zel-tpf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("pats.txt"),
            "//a:b # comment\n\n  //c/...  \n# only comment\n-//c/d\n",
        )
        .unwrap();
        let got = read_target_patterns(&[], "pats.txt", &dir).unwrap();
        assert_eq!(got, vec!["//a:b", "//c/...", "-//c/d"]);
        assert_eq!(
            read_target_patterns(&["//x".to_string()], "pats.txt", &dir).unwrap_err(),
            "Command-line target pattern and --target_pattern_file cannot both be specified"
        );
        let err = read_target_patterns(&[], "missing.txt", &dir).unwrap_err();
        assert!(err.starts_with("I/O error reading from "), "{err}");
        assert!(
            err.ends_with("missing.txt (No such file or directory)"),
            "{err}"
        );
        assert_eq!(
            read_target_patterns(&["//x".to_string()], "", &dir).unwrap(),
            vec!["//x"]
        );
        std::fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn parse_with_package_context_rules() {
        let ext_repo = RepositoryName::create("ext+1").unwrap();
        let ext_pkg = PackageIdentifier::create(ext_repo, PathFragment::create("sub")).unwrap();
        let mapping = RepositoryMapping::new(HashMap::new(), RepositoryName::main());
        // `//pkg:t` resolves against the package context's repository (`@ext+1`),
        // except `//conditions:*` and `//visibility:*` which always resolve to main repo.
        assert_eq!(
            Label::parse_with_package_context("//foo:bar", &ext_pkg, &mapping)
                .unwrap()
                .canonical_form(),
            "@@ext+1//foo:bar"
        );
        assert_eq!(
            Label::parse_with_package_context("//conditions:default", &ext_pkg, &mapping)
                .unwrap()
                .canonical_form(),
            "//conditions:default"
        );
        assert_eq!(
            Label::parse_with_package_context("//visibility:public", &ext_pkg, &mapping)
                .unwrap()
                .canonical_form(),
            "//visibility:public"
        );
        // Package-relative `foo/.` strips `/.`.
        assert_eq!(
            Label::parse_with_package_context("foo/.", &ext_pkg, &mapping)
                .unwrap()
                .name(),
            "foo"
        );
        // `...` and `foo/...` and `foo:bar` (without leading // or @ or :) are rejected.
        assert!(Label::parse_with_package_context("...", &ext_pkg, &mapping).is_err());
        assert!(Label::parse_with_package_context("foo/...", &ext_pkg, &mapping).is_err());
        assert!(Label::parse_with_package_context("foo:bar", &ext_pkg, &mapping).is_err());
    }

    #[test]
    fn visibility_and_conditions_pin_to_main_repo() {
        let ext = RepositoryName::create("ext+1.0").unwrap();
        let mapping = RepositoryMapping::new(HashMap::new(), ext.clone());
        let vis = Label::parse_with_repo_mapping("//visibility:public", &mapping).unwrap();
        assert!(
            vis.repository().is_main(),
            "visibility must pin to main repo: {vis}"
        );
        let cond = Label::parse_with_repo_mapping("//conditions:default", &mapping).unwrap();
        assert!(
            cond.repository().is_main(),
            "conditions must pin to main repo: {cond}"
        );
        let normal = Label::parse_with_repo_mapping("//pkg:tgt", &mapping).unwrap();
        assert_eq!(normal.repository(), &ext);
    }

    #[test]
    fn repo_mapping_and_package_context() {
        let ext_repo = RepositoryName::create("dep+").unwrap();
        let mut entries = std::collections::HashMap::new();
        entries.insert(
            "orig_repo".to_string(),
            RepositoryName::create("new_repo").unwrap(),
        );
        let mapping = RepositoryMapping::new(entries, ext_repo.clone());
        // `@//` resolves to the main repository even when owned by an external repo.
        assert_eq!(mapping.get(""), RepositoryName::main());

        let base_pkg = PackageIdentifier::create(ext_repo, PathFragment::create("baz")).unwrap();
        // Relative and `//foo:bar` labels inherit the base package's repository.
        assert_eq!(
            Label::parse_with_package_context("//foo:bar", &base_pkg, &mapping)
                .unwrap()
                .canonical_form(),
            "@@dep+//foo:bar"
        );
        assert_eq!(
            Label::parse_with_package_context(":local", &base_pkg, &mapping)
                .unwrap()
                .canonical_form(),
            "@@dep+//baz:local"
        );
        // `@//...` resolves to main repo.
        assert_eq!(
            Label::parse_with_package_context("@//d:three", &base_pkg, &mapping)
                .unwrap()
                .canonical_form(),
            "//d:three"
        );
        // `//conditions` and `//visibility` are forced to main repo.
        assert_eq!(
            Label::parse_with_package_context("//conditions:default", &base_pkg, &mapping)
                .unwrap()
                .canonical_form(),
            "//conditions:default"
        );
        assert_eq!(
            Label::parse_with_package_context("//visibility:public", &base_pkg, &mapping)
                .unwrap()
                .canonical_form(),
            "//visibility:public"
        );
        // Apparent repo name resolves via mapping.
        assert_eq!(
            Label::parse_with_package_context("@orig_repo//p:t", &base_pkg, &mapping)
                .unwrap()
                .canonical_form(),
            "@@new_repo//p:t"
        );
        // Non-visible repository formatting matches Bazel's unknown-repo representation.
        let unmapped = mapping.get_strict("unknown_dep");
        assert!(!unmapped.is_visible());
        assert_eq!(
            unmapped.canonical_form(),
            "@@[unknown repo 'unknown_dep' requested from @@dep+]"
        );
    }

    #[test]
    fn relative_package_name_resolver_matches_bazel() {
        assert!(RelativePackageNameResolver::new_for_os(
            PathFragment::create_for_os("../outside", OsPathPolicy::Unix),
            true,
            OsPathPolicy::Unix,
        )
        .is_err());
        let resolver = RelativePackageNameResolver::new_for_os(
            PathFragment::create_for_os("a/b", OsPathPolicy::Unix),
            true,
            OsPathPolicy::Unix,
        )
        .unwrap();

        assert_eq!(resolver.resolve("").unwrap(), "a/b");
        assert_eq!(resolver.resolve("c/BUILD").unwrap(), "a/b/c");
        assert_eq!(
            resolver.resolve("c/BUILD.bazel").unwrap(),
            "a/b/c/BUILD.bazel"
        );
        assert_eq!(resolver.resolve("../x").unwrap(), "a/x");
        assert_eq!(resolver.resolve("//").unwrap(), "");
        assert_eq!(resolver.resolve("//foo/bar/BUILD").unwrap(), "foo/bar");
        assert_eq!(resolver.resolve("///abs").unwrap(), "/abs");
        assert_eq!(resolver.resolve("x\\y").unwrap(), "a/b/x\\y");

        let slash_err = resolver.resolve("/foo").unwrap_err();
        assert_eq!(slash_err.message(), "package names may not start with '/'");
        assert_eq!(
            slash_err
                .package_identifier()
                .package_fragment()
                .path_string(),
            "/foo"
        );

        let up_err = resolver.resolve("../../../escape").unwrap_err();
        assert_eq!(
            up_err.message(),
            "package name contains too many '..' segments"
        );

        let keep_build = RelativePackageNameResolver::new_for_os(
            PathFragment::create_for_os("a", OsPathPolicy::Unix),
            false,
            OsPathPolicy::Unix,
        )
        .unwrap();
        assert_eq!(keep_build.resolve("c/BUILD").unwrap(), "a/c/BUILD");
    }

    #[test]
    fn canonical_repo_validation_and_did_you_mean_and_backslash_paths() {
        // Canonical repo in target pattern validates repository characters and `.` / `..`.
        assert!(TargetPattern::parse("@@bad!repo//pkg:tgt", &PathFragment::empty()).is_err());
        assert!(TargetPattern::parse("@@.//pkg:tgt", &PathFragment::empty()).is_err());
        assert!(TargetPattern::parse("@@..//pkg:tgt", &PathFragment::empty()).is_err());

        // `did_you_mean` preserves insertion order and caps edit distance.
        let ordered = RepositoryMapping::new_ordered(
            vec![
                ("fa".to_string(), RepositoryName::create("fa+").unwrap()),
                ("fb".to_string(), RepositoryName::create("fb+").unwrap()),
                (
                    "rules_rs".to_string(),
                    RepositoryName::create("rules_rs+").unwrap(),
                ),
            ],
            RepositoryName::main(),
        );
        assert_eq!(ordered.did_you_mean("fo"), " (did you mean 'fa'?)");
        assert_eq!(
            ordered.did_you_mean("rules_r"),
            " (did you mean 'rules_rs'?)"
        );
        assert_eq!(ordered.did_you_mean("completely_unrelated"), "");

        // Non-visible marker formatting.
        let nv = RepositoryName::create_unvalidated("rules_r")
            .to_non_visible_with_suggestion(RepositoryName::main(), " (did you mean 'rules_rs'?)");
        assert!(!nv.is_visible());
        assert_eq!(
            nv.not_visible_error_message().as_deref(),
            Some("No repository visible as '@rules_r' from main repository (did you mean 'rules_rs'?)")
        );

        // On Unix, `join_unix_relative_path` preserves backslashes while collapsing `.` and `..`.
        assert_eq!(
            join_unix_relative_path("pkg/sub", r"../file\name.txt"),
            r"pkg/file\name.txt"
        );
        let pat = TargetPattern::parse("dir/file.txt", &PathFragment::create("pkg/sub")).unwrap();
        assert_eq!(
            pat,
            TargetPattern::PathAsTarget {
                original: "dir/file.txt".to_string(),
                path: "pkg/sub/dir/file.txt".to_string(),
            }
        );
    }

    #[test]
    fn non_visible_repository_name_and_workspace_root() {
        let main = RepositoryName::main();
        assert!(main.is_visible());
        assert!(main.is_main());
        assert_eq!(main.workspace_root(false), "");
        assert_eq!(main.workspace_root(true), "");

        let ext = RepositoryName::create("foo+1.0").unwrap();
        assert!(ext.is_visible());
        assert!(!ext.is_main());
        assert_eq!(ext.workspace_root(false), "external/foo+1.0");
        assert_eq!(ext.workspace_root(true), "../foo+1.0");

        let non_vis_main_owner =
            RepositoryName::create_unvalidated("bar").to_non_visible(RepositoryName::main());
        assert!(!non_vis_main_owner.is_visible());
        assert!(!non_vis_main_owner.is_main());
        assert_eq!(non_vis_main_owner.name(), "bar");
        assert_eq!(
            non_vis_main_owner.name_with_at(),
            "@@[unknown repo 'bar' requested from @@]"
        );
        assert_eq!(
            non_vis_main_owner.canonical_form(),
            "@@[unknown repo 'bar' requested from @@]"
        );

        let non_vis_ext_owner = RepositoryName::create_unvalidated("baz")
            .to_non_visible_with_suggestion(ext.clone(), " (did you mean 'bazz'?)");
        assert!(!non_vis_ext_owner.is_visible());
        assert_eq!(
            non_vis_ext_owner.canonical_form(),
            "@@[unknown repo 'baz' requested from @@foo+1.0 (did you mean 'bazz'?)]"
        );

        // Even an empty repo name is not main when marked non-visible.
        let non_vis_empty = RepositoryName::create_unvalidated("").to_non_visible(ext);
        assert!(!non_vis_empty.is_main());
        assert_eq!(
            non_vis_empty.canonical_form(),
            "@@[unknown repo '' requested from @@foo+1.0]"
        );
    }

    #[test]
    fn strict_repo_mapping_suggestions_and_builtin_names() {
        let owner = RepositoryName::create("my_mod+").unwrap();
        let mapping = RepositoryMapping::new_ordered(
            vec![
                (
                    "foobar".to_string(),
                    RepositoryName::create("foobar+").unwrap(),
                ),
                (
                    "foobaz".to_string(),
                    RepositoryName::create("foobaz+").unwrap(),
                ),
            ],
            owner.clone(),
        );
        let base_pkg = PackageIdentifier::create(owner, PathFragment::empty()).unwrap();

        // Mapped apparent repo resolves to a visible canonical repo.
        let ok_lbl =
            Label::parse_with_package_context("@foobar//:unused", &base_pkg, &mapping).unwrap();
        assert!(ok_lbl.repository().is_visible());
        assert_eq!(ok_lbl.repository().name(), "foobar+");
        assert_eq!(ok_lbl.workspace_root(false), "external/foobar+");
        assert_eq!(ok_lbl.workspace_root(true), "../foobar+");

        // Unmapped typo produces non-visible repo with insertion-order tie-break suggestion.
        let typo_lbl =
            Label::parse_with_package_context("@foobax//:unused", &base_pkg, &mapping).unwrap();
        assert!(!typo_lbl.repository().is_visible());
        assert_eq!(
            typo_lbl.to_string(),
            "@@[unknown repo 'foobax' requested from @@my_mod+ (did you mean 'foobar'?)]//:unused"
        );

        // `bazel_tools` and `platforms` are NOT exempted when absent from the repo mapping.
        for unmapped in ["bazel_tools", "platforms", "completely_unknown"] {
            let lbl = Label::parse_with_package_context(
                &format!("@{unmapped}//:unused"),
                &base_pkg,
                &mapping,
            )
            .unwrap();
            assert!(
                !lbl.repository().is_visible(),
                "{unmapped} should be non-visible when absent from mapping"
            );
            assert_eq!(
                lbl.to_string(),
                format!("@@[unknown repo '{unmapped}' requested from @@my_mod+]//:unused")
            );
        }

        // `always_fallback` continues to produce visible repositories.
        let fb = Label::parse_canonical("@unmapped//:unused").unwrap();
        assert!(fb.repository().is_visible());
        assert_eq!(fb.repository().name(), "unmapped");
    }
}

mod serialization_codecs {
    use super::{Label, PackageIdentifier, RepositoryName};
    use zel_util::serialization::{Decode, Encode, Reader, Result, SerializationError, Writer};

    impl Encode for RepositoryName {
        fn encode(&self, w: &mut Writer) -> Result<()> {
            w.write_str(&self.name);
            self.owner_repo_if_not_visible
                .as_deref()
                .map(|r| Box::new(r.clone()))
                .encode(w)?;
            w.write_str(&self.did_you_mean_suffix);
            Ok(())
        }
    }

    impl Decode for RepositoryName {
        fn decode(r: &mut Reader<'_>) -> Result<Self> {
            Ok(Self {
                name: r.read_string()?.into(),
                owner_repo_if_not_visible: Option::<Box<RepositoryName>>::decode(r)?
                    .map(|b| std::sync::Arc::new(*b)),
                did_you_mean_suffix: r.read_string()?.into(),
            })
        }
    }

    impl Encode for PackageIdentifier {
        fn encode(&self, w: &mut Writer) -> Result<()> {
            self.repository.encode(w)?;
            self.pkg_fragment.encode(w)
        }
    }

    impl Decode for PackageIdentifier {
        fn decode(r: &mut Reader<'_>) -> Result<Self> {
            let repository = RepositoryName::decode(r)?;
            let pkg_fragment = zel_vfs::PathFragment::decode(r)?;
            PackageIdentifier::create(repository, pkg_fragment)
                .map_err(|e| SerializationError::malformed(e.to_string()))
        }
    }

    impl Encode for Label {
        fn encode(&self, w: &mut Writer) -> Result<()> {
            self.inner.package_identifier.encode(w)?;
            w.write_str(&self.inner.name);
            w.write_bool(self.unambiguous_display);
            Ok(())
        }
    }

    impl Decode for Label {
        fn decode(r: &mut Reader<'_>) -> Result<Self> {
            let package = PackageIdentifier::decode(r)?;
            let name = r.read_string()?;
            let unambiguous = r.read_bool()?;
            let label = Label::create(package, &name)
                .map_err(|e| SerializationError::malformed(e.to_string()))?;
            Ok(if unambiguous {
                label.with_unambiguous_display()
            } else {
                label
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn roundtrip<T: Encode + Decode>(v: &T) -> T {
            let mut w = Writer::new();
            v.encode(&mut w).unwrap();
            let bytes = w.into_bytes();
            let mut r = Reader::new(&bytes);
            let out = T::decode(&mut r).unwrap();
            r.finish().unwrap();
            out
        }

        #[test]
        fn labels_roundtrip_including_repositories() {
            for raw in [
                "//pkg/sub:target",
                "@@rules_cc+//cc:defs.bzl",
                "@@//:root",
                "@@bazel_tools//tools/build_defs:x",
            ] {
                let label = Label::parse_canonical(raw).unwrap();
                assert_eq!(roundtrip(&label), label, "{raw}");
                assert_eq!(roundtrip(&label).canonical_form(), label.canonical_form());
            }
            let unambiguous = Label::parse_canonical("//a:b")
                .unwrap()
                .with_unambiguous_display();
            assert_eq!(
                roundtrip(&unambiguous).unambiguous_canonical_form(),
                unambiguous.unambiguous_canonical_form()
            );
        }

        #[test]
        fn non_visible_repository_roundtrips() {
            let repo = RepositoryName::create_non_visible("missing", &RepositoryName::main());
            let back = roundtrip(&repo);
            assert_eq!(back, repo);
            assert_eq!(
                back.owner_repo_if_not_visible(),
                repo.owner_repo_if_not_visible()
            );
        }
    }
}

#[cfg(test)]
mod target_name_error_tests {
    use super::validator::validate_target_name;

    #[test]
    fn target_name_error_messages_are_unchanged() {
        let cases = [
            ("", "empty target name"),
            ("/a", "target names may not start with '/'"),
            ("../a", "target names may not contain up-level references '..'"),
            ("./a", "target names may not contain '.' as a path segment"),
            ("a//b", "target names may not contain '//' path separators"),
            ("a/", "target names may not end with '/'"),
            (
                "a\r",
                "target names may not end with carriage returns (perhaps the input source is CRLF-terminated)",
            ),
            (
                "a\u{1}",
                "target names may not contain non-printable characters: '\\x01'",
            ),
            ("a:b", "target names may not contain ':'"),
        ];
        for (name, msg) in cases {
            assert_eq!(
                validate_target_name(name).unwrap_err().to_string(),
                msg,
                "{name:?}"
            );
        }
    }
}
