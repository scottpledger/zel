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

//! Building blocks for include scanning.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::sync::Mutex;
use zel_util::java_regex::Regex;
use zel_vfs::{glob_matches, DirentType, FileSystem, PathFragment};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum IncludeStyle {
    Quote,
    Angle,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct IncludeDirective {
    pub path: String,
    pub style: IncludeStyle,
    pub include_next: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SearchPathKind {
    Quote,
    Normal,
    System,
    Framework,
}

#[derive(Clone, Debug)]
struct SearchPath {
    path: PathFragment,
    kind: SearchPathKind,
}

#[derive(Debug)]
pub struct IncludeScanError(String);

impl std::fmt::Display for IncludeScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for IncludeScanError {}

/// Caches followed path-existence checks within a filesystem snapshot.
///
/// Callers must invalidate entries when paths may have changed, or create a new
/// cache for the next build. Errors other than a missing path are not cached.
pub struct PathExistenceCache<'a> {
    fs: &'a dyn FileSystem,
    entries: Mutex<HashMap<PathFragment, bool>>,
}

impl<'a> PathExistenceCache<'a> {
    pub fn new(fs: &'a dyn FileSystem) -> Self {
        Self {
            fs,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn exists(&self, path: &PathFragment) -> io::Result<bool> {
        let mut entries = self.entries.lock().unwrap();
        if let Some(exists) = entries.get(path) {
            return Ok(*exists);
        }
        let exists = match self.fs.stat(path, true) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        entries.insert(path.clone(), exists);
        Ok(exists)
    }

    pub fn invalidate(&self, path: &PathFragment) {
        self.entries.lock().unwrap().remove(path);
    }

    pub fn clear(&self) {
        self.entries.lock().unwrap().clear();
    }
}

/// Parses literal C/C++ and SWIG include directives. All preprocessor branches are scanned,
/// which intentionally over-approximates dependencies without evaluating conditional macros.
pub fn parse_include_directives(text: &str) -> Result<Vec<IncludeDirective>, IncludeScanError> {
    parse_include_directives_with(text, false)
}

/// With `lenient`, computed (macro-expanded) and malformed includes are skipped instead of
/// failing the scan. Only sound when `INCLUDE_HINTS` rules cover the file's computed includes.
fn parse_include_directives_with(
    text: &str,
    lenient: bool,
) -> Result<Vec<IncludeDirective>, IncludeScanError> {
    // Computed `include_next` is never skipped: its search-path origin cannot be reconstructed.
    let literal = |operand: &str, next: bool| match parse_literal_include(operand, next) {
        Err(_) if lenient && !next => Ok(None),
        other => other,
    };
    let text = text.replace("\\\r\n", "").replace("\\\n", "");
    let clean = strip_comments(&text);
    let mut includes = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix('#') {
            let rest = rest.trim_start();
            let (keyword, operand) = split_word(rest);
            let (include_next, is_include) = match keyword {
                "include" | "import" => (false, true),
                "include_next" => (true, true),
                _ => (false, false),
            };
            if is_include {
                if let Some(include) = literal(operand, include_next)? {
                    includes.push(include);
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix('%') {
            let rest = rest.trim_start();
            let (keyword, operand) = split_word(rest);
            if matches!(keyword, "include" | "import") {
                if let Some(include) = literal(operand, false)? {
                    includes.push(include);
                }
            }
        }

        let mut rest = line;
        while let Some(index) = rest.find("__has_include") {
            rest = &rest[index + "__has_include".len()..];
            let rest_trimmed = rest.trim_start();
            if let Some(rest) = rest_trimmed.strip_prefix('(') {
                let operand = rest.trim_start();
                // Probe operands are always parsed strictly: hints never cover them.
                if let Some(include) = parse_literal_include(operand, false)? {
                    includes.push(include);
                }
            } else {
                return Err(IncludeScanError(
                    "unsupported __has_include expression".to_string(),
                ));
            }
        }
    }
    let mut seen = HashSet::new();
    includes.retain(|include| seen.insert(include.clone()));
    Ok(includes)
}

fn split_word(text: &str) -> (&str, &str) {
    let end = text
        .find(|c: char| c.is_whitespace() || c == '(')
        .unwrap_or(text.len());
    (&text[..end], text[end..].trim_start())
}

fn parse_literal_include(
    operand: &str,
    include_next: bool,
) -> Result<Option<IncludeDirective>, IncludeScanError> {
    let Some(first) = operand.chars().next() else {
        return Err(IncludeScanError(
            "include directive has no operand".to_string(),
        ));
    };
    let (style, close) = match first {
        '"' => (IncludeStyle::Quote, '"'),
        '<' => (IncludeStyle::Angle, '>'),
        _ => {
            return Err(IncludeScanError(format!(
                "macro-expanded include is not supported: {operand}"
            )))
        }
    };
    let rest = &operand[first.len_utf8()..];
    let end = rest
        .find(close)
        .ok_or_else(|| IncludeScanError(format!("unterminated include operand: {operand}")))?;
    let path = &rest[..end];
    if path.is_empty() || path.contains('\0') {
        return Err(IncludeScanError(
            "include directive has an invalid path".to_string(),
        ));
    }
    Ok(Some(IncludeDirective {
        path: path.to_string(),
        style,
        include_next,
    }))
}

fn strip_comments(text: &str) -> String {
    #[derive(Clone, Copy, Eq, PartialEq)]
    enum State {
        Normal,
        String,
        Character,
        BlockComment,
        LineComment,
    }
    let mut state = State::Normal;
    let mut escaped = false;
    let mut chars = text.chars().peekable();
    let mut out = String::with_capacity(text.len());
    while let Some(ch) = chars.next() {
        match state {
            State::Normal => match ch {
                '"' => {
                    state = State::String;
                    out.push(ch);
                }
                '\'' => {
                    state = State::Character;
                    out.push(ch);
                }
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    state = State::BlockComment;
                    out.push(' ');
                }
                '/' if chars.peek() == Some(&'/') => {
                    chars.next();
                    state = State::LineComment;
                    out.push(' ');
                }
                _ => out.push(ch),
            },
            State::String | State::Character => {
                out.push(ch);
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if (state == State::String && ch == '"')
                    || (state == State::Character && ch == '\'')
                {
                    state = State::Normal;
                }
            }
            State::BlockComment => {
                if ch == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    state = State::Normal;
                } else if ch == '\n' {
                    out.push('\n');
                }
            }
            State::LineComment => {
                if ch == '\n' {
                    out.push('\n');
                    state = State::Normal;
                }
            }
        }
    }
    out
}

fn compiler_search_paths(argv: &[String]) -> Result<Vec<SearchPath>, IncludeScanError> {
    let mut paths = Vec::new();
    let mut i = 1;
    while i < argv.len() {
        let arg = &argv[i];
        let (kind, prefix) = if arg == "-I" {
            i += 1;
            (Some(SearchPathKind::Normal), true)
        } else if arg == "-iquote" {
            i += 1;
            (Some(SearchPathKind::Quote), true)
        } else if arg == "-isystem" {
            i += 1;
            (Some(SearchPathKind::System), true)
        } else if arg == "-idirafter" {
            return Err(IncludeScanError(
                "-idirafter search order is unsupported".to_string(),
            ));
        } else if arg == "-F" || arg == "-iframework" {
            i += 1;
            (Some(SearchPathKind::Framework), true)
        } else if let Some(path) = arg.strip_prefix("-iquote") {
            paths.push(SearchPath {
                path: PathFragment::create(path),
                kind: SearchPathKind::Quote,
            });
            (None, false)
        } else if let Some(path) = arg.strip_prefix("-isystem") {
            paths.push(SearchPath {
                path: PathFragment::create(path),
                kind: SearchPathKind::System,
            });
            (None, false)
        } else if let Some(path) = arg.strip_prefix("-iframework") {
            paths.push(SearchPath {
                path: PathFragment::create(path),
                kind: SearchPathKind::Framework,
            });
            (None, false)
        } else if let Some(path) = arg.strip_prefix("-I") {
            paths.push(SearchPath {
                path: PathFragment::create(path),
                kind: SearchPathKind::Normal,
            });
            (None, false)
        } else if let Some(path) = arg.strip_prefix("-F") {
            paths.push(SearchPath {
                path: PathFragment::create(path),
                kind: SearchPathKind::Framework,
            });
            (None, false)
        } else {
            (None, false)
        };
        if let Some(kind) = kind {
            if prefix {
                if let Some(path) = argv.get(i) {
                    paths.push(SearchPath {
                        path: PathFragment::create(path),
                        kind,
                    });
                }
            }
        }
        i += 1;
    }
    paths.sort_by_key(|path| match path.kind {
        SearchPathKind::Quote => 0,
        SearchPathKind::Normal => 1,
        SearchPathKind::System => 2,
        SearchPathKind::Framework => 3,
    });
    Ok(paths)
}

fn compiler_forced_includes(argv: &[String]) -> Result<Vec<String>, IncludeScanError> {
    let mut includes = Vec::new();
    let mut index = 1;
    while index < argv.len() {
        let arg = &argv[index];
        if matches!(arg.as_str(), "-include" | "-imacros") {
            index += 1;
            let path = argv
                .get(index)
                .ok_or_else(|| IncludeScanError(format!("{arg} requires an include path")))?;
            includes.push(path.clone());
        } else if let Some(path) = arg
            .strip_prefix("-include")
            .or_else(|| arg.strip_prefix("-imacros"))
        {
            if path.is_empty() {
                return Err(IncludeScanError(format!(
                    "unsupported forced include argument: {arg}"
                )));
            }
            includes.push(path.to_string());
        }
        index += 1;
    }
    Ok(includes)
}

/// Finds all declared files reachable from `roots`. An error means the caller must retain the
/// complete input set; pruning is only safe when every literal include resolves to a declared file.
pub fn scan_transitive_includes(
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    argv: &[String],
    roots: &[PathFragment],
    inputs: &[PathFragment],
) -> Result<HashSet<PathFragment>, IncludeScanError> {
    scan_transitive_includes_with(
        fs,
        execroot,
        argv,
        roots,
        inputs,
        &IncludeHints::empty(),
        &LocalIncludeExtractor,
    )
}

/// Like [`scan_transitive_includes`], additionally applying `hints` (Bazel's `INCLUDE_HINTS`) and
/// extracting inclusions through `extractor` (local parsing or a delegated `grep-includes` run).
pub fn scan_transitive_includes_with(
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    argv: &[String],
    roots: &[PathFragment],
    inputs: &[PathFragment],
    hints: &IncludeHints,
    extractor: &dyn IncludeExtractor,
) -> Result<HashSet<PathFragment>, IncludeScanError> {
    hints.clear_listing_cache();
    let declared: HashSet<PathFragment> = inputs.iter().cloned().collect();
    let paths = compiler_search_paths(argv)?;
    let cache = PathExistenceCache::new(fs);
    let mut included = HashSet::new();
    let mut hinted_origin: HashSet<PathFragment> = HashSet::new();
    let mut pending = VecDeque::new();
    let mut from_search_path: HashMap<PathFragment, Option<usize>> = HashMap::new();
    for root in roots {
        if !declared.contains(root) {
            return Err(IncludeScanError(format!(
                "include scan root is not a declared input: {root}"
            )));
        }
        included.insert(root.clone());
        from_search_path.insert(root.clone(), None);
        pending.push_back(root.clone());
    }
    // "path" hints: extra dependencies for matching -I/-iquote/-isystem search paths.
    for hinted in hints.path_hints(fs, execroot, &paths)? {
        hinted_origin.insert(hinted.clone());
        add_hinted_file(
            &declared,
            &mut included,
            &mut from_search_path,
            &mut pending,
            hinted,
        )?;
    }
    for path in compiler_forced_includes(argv)? {
        let directive = IncludeDirective {
            path,
            style: IncludeStyle::Quote,
            include_next: false,
        };
        let (resolved, search_index) = resolve_include(
            execroot,
            &cache,
            &declared,
            &paths,
            &PathFragment::empty(),
            None,
            &directive,
        )?
        .ok_or_else(|| IncludeScanError("forced include was not resolved".to_string()))?;
        if included.insert(resolved.clone()) {
            from_search_path.insert(resolved.clone(), search_index);
            pending.push_back(resolved);
        }
    }

    while let Some(current) = pending.pop_front() {
        // "file" hints: extra dependencies for matching files.
        for hinted in hints.file_hints(fs, execroot, &current)? {
            hinted_origin.insert(hinted.clone());
            add_hinted_file(
                &declared,
                &mut included,
                &mut from_search_path,
                &mut pending,
                hinted,
            )?;
        }
        let mut directives = match extractor.extract(fs, execroot, &current) {
            Ok(directives) => directives,
            // Computed includes are tolerated only where hints explicitly cover the file.
            Err(_) if hints.covers(&current) => {
                LocalIncludeExtractor::extract_lenient(fs, execroot, &current)?
            }
            Err(error) => return Err(error),
        };
        // A hinted header has no known search-path origin, so `#include_next` from it cannot be
        // resolved faithfully: keep the full input set.
        if hinted_origin.contains(&current) && directives.iter().any(|d| d.include_next) {
            return Err(IncludeScanError(format!(
                "#include_next in hinted header without search path origin: {current}"
            )));
        }
        directives.extend(hints.inclusion_hints(&current));
        for directive in directives {
            let found = resolve_include(
                execroot,
                &cache,
                &declared,
                &paths,
                &current,
                from_search_path.get(&current).copied().flatten(),
                &directive,
            )?;
            if let Some((path, search_index)) = found {
                if included.insert(path.clone()) {
                    from_search_path.insert(path.clone(), search_index);
                    pending.push_back(path);
                }
            }
        }
    }
    Ok(included)
}

fn add_hinted_file(
    declared: &HashSet<PathFragment>,
    included: &mut HashSet<PathFragment>,
    from_search_path: &mut HashMap<PathFragment, Option<usize>>,
    pending: &mut VecDeque<PathFragment>,
    hinted: PathFragment,
) -> Result<(), IncludeScanError> {
    if !declared.contains(&hinted) {
        return Err(IncludeScanError(format!(
            "hinted file is not a declared input: {hinted}"
        )));
    }
    if included.insert(hinted.clone()) {
        from_search_path.insert(hinted.clone(), None);
        pending.push_back(hinted);
    }
    Ok(())
}

fn resolve_include(
    execroot: &PathFragment,
    cache: &PathExistenceCache<'_>,
    declared: &HashSet<PathFragment>,
    paths: &[SearchPath],
    including: &PathFragment,
    including_search_index: Option<usize>,
    directive: &IncludeDirective,
) -> Result<Option<(PathFragment, Option<usize>)>, IncludeScanError> {
    let mut candidates: Vec<(PathFragment, Option<usize>)> = Vec::new();
    if directive.style == IncludeStyle::Quote && !directive.include_next {
        let parent = including
            .parent_directory()
            .unwrap_or_else(PathFragment::empty);
        let search_index = paths
            .iter()
            .position(|search| search.kind != SearchPathKind::Framework && search.path == parent);
        candidates.push((parent.get_relative_str(&directive.path), search_index));
    }

    let start = if directive.include_next {
        including_search_index.map_or(0, |index| index + 1)
    } else {
        0
    };
    for (index, search) in paths.iter().enumerate().skip(start) {
        if directive.style == IncludeStyle::Angle && search.kind == SearchPathKind::Quote {
            continue;
        }
        if search.kind == SearchPathKind::Framework {
            if let Some((framework, header)) = directive.path.split_once('/') {
                candidates.push((
                    search
                        .path
                        .get_relative_str(&format!("{framework}.framework/Headers/{header}")),
                    Some(index),
                ));
                candidates.push((
                    search.path.get_relative_str(&format!(
                        "{framework}.framework/PrivateHeaders/{header}"
                    )),
                    Some(index),
                ));
            }
            continue;
        }
        candidates.push((search.path.get_relative_str(&directive.path), Some(index)));
    }

    let mut resolved: Option<(PathFragment, Option<usize>, bool)> = None;
    for (candidate, search_index) in candidates {
        let absolute = if candidate.is_absolute() {
            candidate.clone()
        } else {
            execroot.get_relative(&candidate)
        };
        let relative = candidate
            .relative_to(execroot)
            .unwrap_or_else(|_| candidate.clone());
        // A declared input always exists for the action, even when it lives only in the remote
        // cache and is not visible on the local file system.
        if !declared.contains(&relative) {
            match cache.exists(&absolute) {
                Ok(false) => continue,
                Err(error) => {
                    return Err(IncludeScanError(format!(
                        "cannot check include {}: {error}",
                        candidate
                    )))
                }
                Ok(true) => {}
            }
        }
        if !declared.contains(&relative) {
            return Err(IncludeScanError(format!(
                "include resolves outside declared inputs: {candidate}"
            )));
        }
        let is_framework = search_index
            .and_then(|index| paths.get(index))
            .is_some_and(|search| search.kind == SearchPathKind::Framework);
        if let Some((found, _, found_is_framework)) = &resolved {
            if found != &relative && *found_is_framework != is_framework {
                return Err(IncludeScanError(format!(
                    "ambiguous framework include resolution: {}",
                    directive.path
                )));
            }
        } else {
            resolved = Some((relative, search_index, is_framework));
        }
    }

    resolved
        .map(|(path, index, _)| Some((path, index)))
        .ok_or_else(|| {
            IncludeScanError(format!(
                "include not found in declared inputs: {}",
                directive.path
            ))
        })
}

/// Extracts the literal inclusions of one scanned file.
pub trait IncludeExtractor: Sync {
    fn extract(
        &self,
        fs: &dyn FileSystem,
        execroot: &PathFragment,
        path: &PathFragment,
    ) -> Result<Vec<IncludeDirective>, IncludeScanError>;
}

/// Reads and parses the file in-process.
pub struct LocalIncludeExtractor;

impl IncludeExtractor for LocalIncludeExtractor {
    fn extract(
        &self,
        fs: &dyn FileSystem,
        execroot: &PathFragment,
        path: &PathFragment,
    ) -> Result<Vec<IncludeDirective>, IncludeScanError> {
        let bytes = fs
            .read_file(&execroot.get_relative(path))
            .map_err(|error| IncludeScanError(format!("cannot read {path}: {error}")))?;
        let text = decode_source(&bytes, path)?;
        parse_include_directives(&text)
    }
}

/// Sources must be valid UTF-8: without the compiler's `-finput-charset` we cannot decode other
/// encodings faithfully, and mis-decoding can hide or change includes, so the scan fails closed.
fn decode_source(bytes: &[u8], path: &PathFragment) -> Result<String, IncludeScanError> {
    String::from_utf8(bytes.to_vec())
        .map_err(|_| IncludeScanError(format!("source is not UTF-8: {path}")))
}

impl LocalIncludeExtractor {
    /// Parses skipping computed includes; callers must ensure hints cover the file.
    fn extract_lenient(
        fs: &dyn FileSystem,
        execroot: &PathFragment,
        path: &PathFragment,
    ) -> Result<Vec<IncludeDirective>, IncludeScanError> {
        let bytes = fs
            .read_file(&execroot.get_relative(path))
            .map_err(|error| IncludeScanError(format!("cannot read {path}: {error}")))?;
        let text = decode_source(&bytes, path)?;
        parse_include_directives_with(&text, true)
    }
}

/// `SpawnIncludeScanner.shouldParseRemotely`: with a threshold of 0 every file is extracted
/// remotely; otherwise only missing files and files larger than the threshold are.
pub fn should_extract_remotely(size: Option<u64>, threshold: u64) -> bool {
    threshold == 0 || size.is_none_or(|size| size > threshold)
}

/// Routes extraction of large (or generated) files to `remote`, which runs `grep-includes`, and
/// keeps small files on the in-process parser.
pub struct ThresholdIncludeExtractor<'a> {
    pub threshold: u64,
    pub remote: &'a dyn IncludeExtractor,
    /// Also parse files that are readable locally, so a computed include still forces the full
    /// input set. Off when extraction runs as a remote spawn: reading a generated header locally
    /// would download it, which is what remote extraction avoids (Bazel trusts `grep-includes`).
    pub parse_readable_locally: bool,
}

impl IncludeExtractor for ThresholdIncludeExtractor<'_> {
    fn extract(
        &self,
        fs: &dyn FileSystem,
        execroot: &PathFragment,
        path: &PathFragment,
    ) -> Result<Vec<IncludeDirective>, IncludeScanError> {
        let size = fs
            .stat(&execroot.get_relative(path), true)
            .ok()
            .map(|status| status.size);
        if should_extract_remotely(size, self.threshold) {
            // grep-includes only reports literal includes. When the file is readable locally,
            // keep the conservative check so computed includes still force the full input set.
            let mut directives = if size.is_some() && self.parse_readable_locally {
                LocalIncludeExtractor.extract(fs, execroot, path)?
            } else {
                Vec::new()
            };
            let mut seen: HashSet<IncludeDirective> = directives.iter().cloned().collect();
            for directive in self.remote.extract(fs, execroot, path)? {
                if seen.insert(directive.clone()) {
                    directives.push(directive);
                }
            }
            Ok(directives)
        } else {
            LocalIncludeExtractor.extract(fs, execroot, path)
        }
    }
}

/// Extracts inclusions by running `grep-includes <input> <output> <c++|swig>` through `run`
/// (`SpawnIncludeScanner.extractInclusions`). `run` receives the command line and executes it
/// against the exec root, locally or through a remote strategy; the output file is then read back.
pub struct GrepIncludesExtractor<'a> {
    pub grep_includes: String,
    pub file_type: &'a str,
    pub run: &'a (dyn Fn(&[String]) -> io::Result<()> + Sync),
}

impl IncludeExtractor for GrepIncludesExtractor<'_> {
    fn extract(
        &self,
        fs: &dyn FileSystem,
        execroot: &PathFragment,
        path: &PathFragment,
    ) -> Result<Vec<IncludeDirective>, IncludeScanError> {
        // A private scratch file per extraction: independent of the input path (which may be
        // absolute or contain `..`) and unique across concurrent scans.
        static NEXT_OUTPUT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let output = PathFragment::create(&format!("zel-grepped_includes_{}", self.file_type))
            .get_relative_str(&format!(
                "{}-{}",
                std::process::id(),
                NEXT_OUTPUT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
        let output_abs = execroot.get_relative(&output);
        if let Some(parent) = output_abs.parent_directory() {
            fs.create_directory_and_parents(&parent)
                .map_err(|error| IncludeScanError(format!("cannot create {parent}: {error}")))?;
        }
        let command = vec![
            self.grep_includes.clone(),
            path.path_string().to_string(),
            output.path_string().to_string(),
            self.file_type.to_string(),
        ];
        // The scratch file is removed on every path, including a failed tool run.
        let ran = (self.run)(&command)
            .map_err(|error| IncludeScanError(format!("grep-includes failed on {path}: {error}")));
        let bytes = ran.and_then(|()| {
            fs.read_file(&output_abs).map_err(|error| {
                IncludeScanError(format!("Error reading include file {output}: {error}"))
            })
        });
        let _ = fs.delete(&output_abs);
        let bytes = bytes?;
        // Paths are UTF-8 throughout Zel; reject output that is not, so extraction falls back.
        let text = String::from_utf8(bytes).map_err(|_| {
            IncludeScanError(format!("grep-includes output for {path} is not UTF-8"))
        })?;
        parse_grep_includes_output(&text)
    }
}

/// Parses `grep-includes` output: one inclusion per line, the first character giving the kind
/// (`"` quote, `<` angle, `q` next-quote, `a` next-angle).
pub fn parse_grep_includes_output(output: &str) -> Result<Vec<IncludeDirective>, IncludeScanError> {
    let mut includes = Vec::new();
    for line in output.split('\n') {
        let mut chars = line.chars();
        let Some(kind) = chars.next() else { continue };
        let (style, include_next) = match kind {
            '"' => (IncludeStyle::Quote, false),
            '<' => (IncludeStyle::Angle, false),
            'q' => (IncludeStyle::Quote, true),
            'a' => (IncludeStyle::Angle, true),
            other => {
                return Err(IncludeScanError(format!(
                    "Illegal inclusion kind '{other}'"
                )))
            }
        };
        includes.push(IncludeDirective {
            path: chars.as_str().to_string(),
            style,
            include_next,
        });
    }
    Ok(includes)
}

const HINTS_ALLOWED_PREFIX: &str = "third_party/";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HintKind {
    Path,
    File,
    IncludeQuote,
    IncludeAngle,
}

struct HintRule {
    kind: HintKind,
    pattern: Regex,
    find_root: String,
    find_filter: Option<String>,
}

/// Bazel's `IncludeParser.Hints`: regexp rules read from an `INCLUDE_HINTS` file that supply
/// dependencies the literal scanner cannot see (computed includes). Each non-blank, non-comment
/// line is `file|path|include_quote|include_angle  pattern  find-root  [find-filter]`.
#[derive(Default)]
pub struct IncludeHints {
    rules: Vec<HintRule>,
    /// Recursive listings by hint root, valid for one scan (hints are built per action).
    listings: Mutex<HashMap<(PathFragment, PathFragment), Vec<PathFragment>>>,
}

impl IncludeHints {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Listings are valid for a single scan; each scan starts with an empty cache.
    fn clear_listing_cache(&self) {
        self.listings.lock().unwrap().clear();
    }

    /// `Hints.getRules`.
    pub fn parse(text: &str) -> Result<Self, IncludeScanError> {
        let mut rules = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let tokens: Vec<&str> = line.split_whitespace().collect();
            if tokens.len() != 3 && tokens.len() != 4 {
                return Err(IncludeScanError(format!("Malformed hint line: {line}")));
            }
            let kind = match tokens[0].to_ascii_uppercase().as_str() {
                "PATH" => HintKind::Path,
                "FILE" => HintKind::File,
                "INCLUDE_QUOTE" => HintKind::IncludeQuote,
                "INCLUDE_ANGLE" => HintKind::IncludeAngle,
                _ => return Err(IncludeScanError(format!("Invalid type on: {line}"))),
            };
            let is_include = matches!(kind, HintKind::IncludeQuote | HintKind::IncludeAngle);
            if tokens.len() == 3 && !is_include {
                return Err(IncludeScanError(format!("Invalid type on: {line}")));
            }
            if tokens.len() == 4 {
                if is_include {
                    return Err(IncludeScanError(format!("Invalid type on: {line}")));
                }
                if !tokens[1]
                    .trim_start_matches('(')
                    .starts_with(HINTS_ALLOWED_PREFIX)
                {
                    return Err(IncludeScanError(format!(
                        "Illegal hint regex on: {line}\n{} does not match only paths in {HINTS_ALLOWED_PREFIX}",
                        tokens[1]
                    )));
                }
            }
            // Include hints use the third column as a literal inclusion, not a replacement.
            let find_root = if is_include {
                tokens[2].to_string()
            } else {
                tokens[2].replace('\\', "$")
            };
            if !is_include {
                validate_group_references(tokens[1], &find_root).map_err(|error| {
                    IncludeScanError(format!("Invalid hint replacement on: {line}\n  {error}"))
                })?;
            }
            if let Some(filter) = tokens.get(3) {
                // A recursive wildcard must occupy a whole path segment (`**/x`, not `**.h`).
                if filter.starts_with('/')
                    || filter.split('/').any(|segment| {
                        segment.is_empty()
                            || segment == "."
                            || segment == ".."
                            || (segment.contains("**") && segment != "**")
                    })
                {
                    return Err(IncludeScanError(format!(
                        "Invalid hint glob on: {line}\n  segments must be non-empty, not `.`/`..`, and `**` must be its own segment"
                    )));
                }
            }
            let pattern = Regex::new(&format!("^(?:{})$", tokens[1])).map_err(|error| {
                IncludeScanError(format!("Malformed hint regex on: {line}\n  {error:?}"))
            })?;
            rules.push(HintRule {
                kind,
                pattern,
                find_root,
                find_filter: tokens.get(3).map(std::string::ToString::to_string),
            });
        }
        Ok(Self {
            rules,
            listings: Mutex::new(HashMap::new()),
        })
    }

    /// Whether a `file`, `include_quote` or `include_angle` rule matches `path`, i.e. the hints
    /// stand in for the includes the literal scanner cannot see.
    fn covers(&self, path: &PathFragment) -> bool {
        let path = path.path_string();
        self.rules.iter().any(|rule| match rule.kind {
            HintKind::Path => false,
            HintKind::IncludeQuote | HintKind::IncludeAngle => rule.pattern.full_match(path),
            // A `file` rule only applies under `third_party/` with a root that stays there.
            HintKind::File => {
                path.starts_with(HINTS_ALLOWED_PREFIX)
                    && rule.pattern.full_match(path)
                    && is_under_third_party(
                        PathFragment::create(&rule.pattern.replace_all(path, &rule.find_root))
                            .path_string(),
                    )
            }
        })
    }

    /// "include_quote"/"include_angle" hints: extra inclusions for a matching file.
    fn inclusion_hints(&self, path: &PathFragment) -> Vec<IncludeDirective> {
        let path = path.path_string();
        let mut out: Vec<IncludeDirective> = Vec::new();
        for rule in &self.rules {
            let style = match rule.kind {
                HintKind::IncludeQuote => IncludeStyle::Quote,
                HintKind::IncludeAngle => IncludeStyle::Angle,
                _ => continue,
            };
            if rule.pattern.full_match(path) {
                let directive = IncludeDirective {
                    path: rule.find_root.clone(),
                    style,
                    include_next: false,
                };
                if !out.contains(&directive) {
                    out.push(directive);
                }
            }
        }
        out
    }

    /// "file" hints: files found under the substituted root for a matching file under `third_party/`.
    fn file_hints(
        &self,
        fs: &dyn FileSystem,
        execroot: &PathFragment,
        path: &PathFragment,
    ) -> Result<Vec<PathFragment>, IncludeScanError> {
        if !path.path_string().starts_with(HINTS_ALLOWED_PREFIX) {
            return Ok(Vec::new());
        }
        self.expand(fs, execroot, HintKind::File, &[path.path_string()])
    }

    /// "path" hints: files found for matching search paths under `third_party/`.
    fn path_hints(
        &self,
        fs: &dyn FileSystem,
        execroot: &PathFragment,
        search_paths: &[SearchPath],
    ) -> Result<Vec<PathFragment>, IncludeScanError> {
        // Absolute search directories under the exec root are matched by their exec-relative path.
        let strings: Vec<String> = search_paths
            .iter()
            .filter_map(|search| {
                if search.path.is_absolute() {
                    search
                        .path
                        .relative_to(execroot)
                        .ok()
                        .map(|path| path.path_string().to_string())
                } else {
                    Some(search.path.path_string().to_string())
                }
            })
            .filter(|path| path.starts_with(HINTS_ALLOWED_PREFIX))
            .collect();
        let strings: Vec<&str> = strings.iter().map(String::as_str).collect();
        self.expand(fs, execroot, HintKind::Path, &strings)
    }

    fn expand(
        &self,
        fs: &dyn FileSystem,
        execroot: &PathFragment,
        kind: HintKind,
        candidates: &[&str],
    ) -> Result<Vec<PathFragment>, IncludeScanError> {
        let mut found = std::collections::BTreeSet::new();
        for rule in self.rules.iter().filter(|rule| rule.kind == kind) {
            for candidate in candidates
                .iter()
                .filter(|candidate| rule.pattern.full_match(candidate))
            {
                let root =
                    PathFragment::create(&rule.pattern.replace_all(candidate, &rule.find_root));
                if !is_under_third_party(root.path_string()) {
                    continue;
                }
                let filter = rule.find_filter.as_deref().unwrap_or("");
                let files = {
                    let mut cache = self.listings.lock().unwrap();
                    match cache.get(&(execroot.clone(), root.clone())) {
                        Some(files) => files.clone(),
                        None => {
                            let mut files = Vec::new();
                            list_files(fs, execroot, &root, &PathFragment::empty(), &mut files)?;
                            cache.insert((execroot.clone(), root.clone()), files.clone());
                            files
                        }
                    }
                };
                for relative in files {
                    // `glob_matches` is byte-oriented for `?`; refuse to guess for non-ASCII names.
                    if filter.contains('?') && !relative.path_string().is_ascii() {
                        return Err(IncludeScanError(format!(
                            "non-ASCII hinted file with `?` glob: {relative}"
                        )));
                    }
                    if glob_matches(filter, relative.path_string()) {
                        found.insert(root.get_relative(&relative).path_string().to_string());
                    }
                }
            }
        }
        Ok(found
            .iter()
            .map(|path| PathFragment::create(path))
            .collect())
    }
}

/// Component-aware check that `path` is `third_party` or lies beneath it.
fn is_under_third_party(path: &str) -> bool {
    path == HINTS_ALLOWED_PREFIX.trim_end_matches('/') || path.starts_with(HINTS_ALLOWED_PREFIX)
}

/// Number of capturing groups in a Java regex (unescaped `(` outside classes that is not a
/// non-capturing/lookaround group; named groups count).
fn capture_group_count(pattern: &str) -> usize {
    let chars: Vec<char> = pattern.chars().collect();
    let (mut count, mut in_class, mut i) = (0, false, 0);
    while i < chars.len() {
        match chars[i] {
            '\\' if chars.get(i + 1) == Some(&'Q') => {
                // Skip a `\Q...\E` literal.
                i += 2;
                while i < chars.len() && !(chars[i] == '\\' && chars.get(i + 1) == Some(&'E')) {
                    i += 1;
                }
                i += 1;
            }
            '\\' => i += 1,
            '[' => in_class = true,
            ']' => in_class = false,
            '(' if !in_class => {
                let plain = chars.get(i + 1) != Some(&'?');
                let named = chars.get(i + 1) == Some(&'?')
                    && chars.get(i + 2) == Some(&'<')
                    && !matches!(chars.get(i + 3), Some('=') | Some('!'));
                if plain || named {
                    count += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    count
}

/// Rejects `$N` references to groups the pattern does not define.
fn validate_group_references(pattern: &str, replacement: &str) -> Result<(), String> {
    let groups = capture_group_count(pattern);
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '$' {
            match chars.peek() {
                Some(d) if d.is_ascii_digit() => {
                    if (d.to_digit(10).unwrap() as usize) > groups {
                        return Err(format!("No group {d}"));
                    }
                }
                _ => return Err("Illegal group reference".to_string()),
            }
        }
    }
    Ok(())
}

fn list_files(
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    root: &PathFragment,
    relative: &PathFragment,
    out: &mut Vec<PathFragment>,
) -> Result<(), IncludeScanError> {
    let dir = execroot.get_relative(&root.get_relative(relative));
    let entries = match fs.readdir(&dir) {
        Ok(entries) => entries,
        // A missing hint root (e.g. a typo) must not count as an empty listing.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound && !relative.path_string().is_empty() =>
        {
            return Ok(())
        }
        Err(error) => return Err(IncludeScanError(format!("cannot list {dir}: {error}"))),
    };
    for entry in entries {
        let child = relative.get_relative_str(&entry.name);
        let abs = execroot.get_relative(&root.get_relative(&child));
        let is_dir = match entry.dirent_type {
            DirentType::Directory => true,
            DirentType::Symlink | DirentType::Unknown => {
                // Directory symlinks can form cycles; keep the full input set instead.
                let is_dir = fs
                    .stat(&abs, true)
                    .map(|status| status.is_directory)
                    .unwrap_or(false);
                if is_dir {
                    return Err(IncludeScanError(format!(
                        "hint root contains a directory symlink: {abs}"
                    )));
                }
                false
            }
            DirentType::File => false,
        };
        if is_dir {
            list_files(fs, execroot, root, &child, out)?;
        } else {
            out.push(child);
        }
    }
    Ok(())
}

pub fn is_prunable_header(path: &PathFragment) -> bool {
    let name = path.base_name();
    let Some((_, extension)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "h" | "hh" | "hpp" | "hxx" | "inc" | "inl" | "ipp" | "tcc" | "def"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_vfs::InMemoryFileSystem;

    #[test]
    fn caches_hits_and_misses_until_invalidated() {
        let fs = InMemoryFileSystem::default();
        let path = PathFragment::create("/header.h");
        let cache = PathExistenceCache::new(&fs);

        assert!(!cache.exists(&path).unwrap());
        fs.write_file(&path, b"header").unwrap();
        assert!(!cache.exists(&path).unwrap());
        cache.invalidate(&path);
        assert!(cache.exists(&path).unwrap());
        fs.delete(&path).unwrap();
        assert!(cache.exists(&path).unwrap());
        cache.clear();
        assert!(!cache.exists(&path).unwrap());
    }

    #[test]
    fn follows_symlinks() {
        let fs = InMemoryFileSystem::default();
        let target = PathFragment::create("/target.h");
        let link = PathFragment::create("/link.h");
        fs.create_symbolic_link(&link, &target).unwrap();
        let cache = PathExistenceCache::new(&fs);
        assert!(!cache.exists(&link).unwrap());
        fs.write_file(&target, b"header").unwrap();
        cache.invalidate(&link);
        assert!(cache.exists(&link).unwrap());
    }

    #[test]
    fn errors_are_not_cached_as_missing_paths() {
        let fs = InMemoryFileSystem::default();
        let path = PathFragment::create("/loop.h");
        fs.create_symbolic_link(&path, &path).unwrap();
        let cache = PathExistenceCache::new(&fs);

        assert_eq!(
            cache.exists(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs.delete(&path).unwrap();
        fs.write_file(&path, b"header").unwrap();
        assert!(cache.exists(&path).unwrap());
    }

    #[test]
    fn parses_cpp_and_swig_directives_without_comments() {
        let includes = parse_include_directives(
            r##"
                // #include "ignored.h"
                #include "local.h"
                #include_next <next.h>
                #import <framework/header.h>
                #if __has_include("optional.h")
                %include "interface.i"
                "#include" "not-a-directive.h"
            "##,
        )
        .unwrap();
        assert_eq!(
            includes,
            vec![
                IncludeDirective {
                    path: "local.h".into(),
                    style: IncludeStyle::Quote,
                    include_next: false,
                },
                IncludeDirective {
                    path: "next.h".into(),
                    style: IncludeStyle::Angle,
                    include_next: true,
                },
                IncludeDirective {
                    path: "framework/header.h".into(),
                    style: IncludeStyle::Angle,
                    include_next: false,
                },
                IncludeDirective {
                    path: "optional.h".into(),
                    style: IncludeStyle::Quote,
                    include_next: false,
                },
                IncludeDirective {
                    path: "interface.i".into(),
                    style: IncludeStyle::Quote,
                    include_next: false,
                },
            ]
        );
    }

    #[test]
    fn macro_expanded_includes_force_safe_fallback() {
        assert!(parse_include_directives("#include HEADER\n").is_err());
    }

    #[test]
    fn scans_only_transitive_declared_includes() {
        let fs = InMemoryFileSystem::default();
        fs.create_directory_and_parents(&PathFragment::create("/workspace"))
            .unwrap();
        for (path, content) in [
            ("/workspace/src.cc", b"#include \"used.h\"\n".as_slice()),
            ("/workspace/used.h", b"#include <nested.h>\n".as_slice()),
            ("/workspace/nested.h", b"".as_slice()),
            ("/workspace/unused.h", b"".as_slice()),
        ] {
            fs.write_file(&PathFragment::create(path), content).unwrap();
        }
        let root = PathFragment::create("/workspace");
        let roots = vec![PathFragment::create("src.cc")];
        let inputs = vec![
            roots[0].clone(),
            PathFragment::create("used.h"),
            PathFragment::create("nested.h"),
            PathFragment::create("unused.h"),
        ];
        let found =
            scan_transitive_includes(&fs, &root, &["cc".into(), "-I.".into()], &roots, &inputs)
                .unwrap();
        assert!(found.contains(&PathFragment::create("used.h")));
        assert!(found.contains(&PathFragment::create("nested.h")));
        assert!(!found.contains(&PathFragment::create("unused.h")));
    }

    #[test]
    fn unresolved_or_undeclared_includes_fail_closed() {
        let fs = InMemoryFileSystem::default();
        fs.create_directory_and_parents(&PathFragment::create("/workspace"))
            .unwrap();
        fs.write_file(
            &PathFragment::create("/workspace/src.cc"),
            b"#include \"missing.h\"\n",
        )
        .unwrap();
        let root = PathFragment::create("/workspace");
        let roots = vec![PathFragment::create("src.cc")];
        assert!(scan_transitive_includes(&fs, &root, &[], &roots, &roots).is_err());
    }

    #[test]
    fn resolves_include_next_and_framework_headers() {
        let fs = InMemoryFileSystem::default();
        fs.create_directory_and_parents(&PathFragment::create("/workspace/first"))
            .unwrap();
        fs.create_directory_and_parents(&PathFragment::create("/workspace/second"))
            .unwrap();
        fs.create_directory_and_parents(&PathFragment::create(
            "/workspace/frameworks/Foo.framework/Headers",
        ))
        .unwrap();
        for (path, content) in [
            (
                "/workspace/src.cc",
                b"#include <chain.h>\n#include <Foo/Bar.h>\n".as_slice(),
            ),
            (
                "/workspace/first/chain.h",
                b"#include_next <chain.h>\n".as_slice(),
            ),
            ("/workspace/second/chain.h", b"".as_slice()),
            (
                "/workspace/frameworks/Foo.framework/Headers/Bar.h",
                b"".as_slice(),
            ),
            (
                "/workspace/forced.h",
                b"#include \"forced-dep.h\"\n".as_slice(),
            ),
            ("/workspace/forced-dep.h", b"".as_slice()),
        ] {
            fs.write_file(&PathFragment::create(path), content).unwrap();
        }
        let root = PathFragment::create("/workspace");
        let roots = vec![PathFragment::create("src.cc")];
        let inputs = vec![
            roots[0].clone(),
            PathFragment::create("first/chain.h"),
            PathFragment::create("second/chain.h"),
            PathFragment::create("frameworks/Foo.framework/Headers/Bar.h"),
            PathFragment::create("forced.h"),
            PathFragment::create("forced-dep.h"),
        ];
        let argv = vec![
            "cc".into(),
            "-include".into(),
            "forced.h".into(),
            "-Ifirst".into(),
            "-Isecond".into(),
            "-Fframeworks".into(),
        ];
        let found = scan_transitive_includes(&fs, &root, &argv, &roots, &inputs).unwrap();
        assert!(found.contains(&PathFragment::create("first/chain.h")));
        assert!(found.contains(&PathFragment::create("second/chain.h")));
        assert!(found.contains(&PathFragment::create(
            "frameworks/Foo.framework/Headers/Bar.h"
        )));
        assert!(found.contains(&PathFragment::create("forced.h")));
        assert!(found.contains(&PathFragment::create("forced-dep.h")));
        assert!(compiler_search_paths(&["cc".into(), "-idirafter".into(), "late".into()]).is_err());
    }

    #[test]
    fn grep_includes_output_and_remote_threshold() {
        let includes = parse_grep_includes_output("\"a.h\n<b.h\nqc.h\nad.h\n\n").unwrap();
        assert_eq!(includes.len(), 4);
        assert!(includes[2].include_next && includes[2].style == IncludeStyle::Quote);
        assert!(includes[3].include_next && includes[3].style == IncludeStyle::Angle);
        assert!(parse_grep_includes_output("xbad\n").is_err());
        assert!(should_extract_remotely(Some(1), 0));
        assert!(should_extract_remotely(None, 10));
        assert!(should_extract_remotely(Some(11), 10));
        assert!(!should_extract_remotely(Some(10), 10));
    }

    struct FixedExtractor;
    impl IncludeExtractor for FixedExtractor {
        fn extract(
            &self,
            _: &dyn FileSystem,
            _: &PathFragment,
            _: &PathFragment,
        ) -> Result<Vec<IncludeDirective>, IncludeScanError> {
            parse_grep_includes_output("\"remote.h\n")
        }
    }

    #[test]
    fn large_files_use_the_remote_extractor() {
        let fs = InMemoryFileSystem::default();
        fs.create_directory_and_parents(&PathFragment::create("/workspace"))
            .unwrap();
        fs.write_file(
            &PathFragment::create("/workspace/big.cc"),
            b"#include \"local.h\"\n// padding padding padding\n",
        )
        .unwrap();
        fs.write_file(&PathFragment::create("/workspace/remote.h"), b"")
            .unwrap();
        fs.write_file(&PathFragment::create("/workspace/local.h"), b"")
            .unwrap();
        let root = PathFragment::create("/workspace");
        let roots = vec![PathFragment::create("big.cc")];
        let inputs = vec![
            roots[0].clone(),
            PathFragment::create("remote.h"),
            PathFragment::create("local.h"),
        ];
        let remote = FixedExtractor;
        let extractor = ThresholdIncludeExtractor {
            threshold: 8,
            remote: &remote,
            parse_readable_locally: true,
        };
        let found = scan_transitive_includes_with(
            &fs,
            &root,
            &["cc".into(), "-I.".into()],
            &roots,
            &inputs,
            &IncludeHints::empty(),
            &extractor,
        )
        .unwrap();
        assert!(found.contains(&PathFragment::create("remote.h")));
        assert!(found.contains(&PathFragment::create("local.h")));
    }

    struct RemoteOnlyExtractor;
    impl IncludeExtractor for RemoteOnlyExtractor {
        fn extract(
            &self,
            _: &dyn FileSystem,
            _: &PathFragment,
            path: &PathFragment,
        ) -> Result<Vec<IncludeDirective>, IncludeScanError> {
            // Only `src.cc` has includes; a local read of anything would be a bug.
            if path.path_string() == "src.cc" {
                parse_grep_includes_output("\"a.h\n")
            } else {
                Ok(Vec::new())
            }
        }
    }

    #[test]
    fn declared_remote_only_headers_win_over_later_local_candidates() {
        // `first/a.h` exists only in the remote cache (declared, not on disk); a same-named
        // local header on a later search path must not take its place.
        let fs = InMemoryFileSystem::default();
        for dir in ["/workspace/first", "/workspace/second"] {
            fs.create_directory_and_parents(&PathFragment::create(dir))
                .unwrap();
        }
        fs.write_file(&PathFragment::create("/workspace/second/a.h"), b"")
            .unwrap();
        let root = PathFragment::create("/workspace");
        let roots = vec![PathFragment::create("src.cc")];
        let inputs = vec![
            roots[0].clone(),
            PathFragment::create("first/a.h"),
            PathFragment::create("second/a.h"),
        ];
        let extractor = ThresholdIncludeExtractor {
            threshold: 0,
            remote: &RemoteOnlyExtractor,
            parse_readable_locally: false,
        };
        let found = scan_transitive_includes_with(
            &fs,
            &root,
            &["cc".into(), "-Ifirst".into(), "-Isecond".into()],
            &roots,
            &inputs,
            &IncludeHints::empty(),
            &extractor,
        )
        .unwrap();
        assert!(found.contains(&PathFragment::create("first/a.h")));
        assert!(!found.contains(&PathFragment::create("second/a.h")));
    }

    #[test]
    fn hints_add_computed_dependencies() {
        let fs = InMemoryFileSystem::default();
        for dir in [
            "/workspace/third_party/lib/impl",
            "/workspace/third_party/path",
        ] {
            fs.create_directory_and_parents(&PathFragment::create(dir))
                .unwrap();
        }
        for (path, content) in [
            (
                "/workspace/src.cc",
                b"#include \"third_party/lib/api.h\"\n".as_slice(),
            ),
            ("/workspace/third_party/lib/api.h", b"".as_slice()),
            ("/workspace/third_party/lib/impl/a.h", b"".as_slice()),
            ("/workspace/third_party/lib/impl/b.txt", b"".as_slice()),
            ("/workspace/third_party/path/p.h", b"".as_slice()),
            ("/workspace/extra.h", b"".as_slice()),
        ] {
            fs.write_file(&PathFragment::create(path), content).unwrap();
        }
        let hints = IncludeHints::parse(
            "# comment\n\
             file (third_party/lib)/api.h \\1/impl *.h\n\
             path (third_party/path) \\1 *.h\n\
             include_quote src.cc extra.h\n",
        )
        .unwrap();
        let root = PathFragment::create("/workspace");
        let roots = vec![PathFragment::create("src.cc")];
        let inputs: Vec<_> = [
            "src.cc",
            "third_party/lib/api.h",
            "third_party/lib/impl/a.h",
            "third_party/lib/impl/b.txt",
            "third_party/path/p.h",
            "extra.h",
        ]
        .into_iter()
        .map(PathFragment::create)
        .collect();
        let argv = vec!["cc".into(), "-I.".into(), "-Ithird_party/path".into()];
        let found = scan_transitive_includes_with(
            &fs,
            &root,
            &argv,
            &roots,
            &inputs,
            &hints,
            &LocalIncludeExtractor,
        )
        .unwrap();
        assert!(found.contains(&PathFragment::create("third_party/lib/impl/a.h")));
        assert!(found.contains(&PathFragment::create("third_party/path/p.h")));
        assert!(found.contains(&PathFragment::create("extra.h")));
        assert!(!found.contains(&PathFragment::create("third_party/lib/impl/b.txt")));
    }

    #[test]
    fn malformed_hints_are_rejected() {
        assert!(IncludeHints::parse("file onlytwo tokens\n").is_err());
        assert!(IncludeHints::parse("bogus a b\n").is_err());
        assert!(IncludeHints::parse("file third_party/a third_party **.h\n").is_err());
        assert!(IncludeHints::parse("file third_party/\\Q(a)\\E third_party/\\1 *.h\n").is_err());
        assert!(IncludeHints::parse("file src/.* root *.h\n").is_err());
        assert!(IncludeHints::parse("file third_party/( root *.h\n").is_err());
        assert!(IncludeHints::parse("\n# only comments\n")
            .unwrap()
            .rules
            .is_empty());
    }

    #[test]
    fn grep_includes_extractor_runs_tool_and_reads_output() {
        let fs = InMemoryFileSystem::default();
        fs.create_directory_and_parents(&PathFragment::create("/workspace"))
            .unwrap();
        fs.write_file(&PathFragment::create("/workspace/gen.h"), b"")
            .unwrap();
        let root = PathFragment::create("/workspace");
        let run = |command: &[String]| -> io::Result<()> {
            assert_eq!(command[0], "tools/grep-includes");
            assert_eq!(command[1], "gen.h");
            assert_eq!(command[3], "c++");
            fs.write_file(&root.get_relative_str(&command[2]), b"\"dep.h\n")
        };
        let extractor = GrepIncludesExtractor {
            grep_includes: "tools/grep-includes".into(),
            file_type: "c++",
            run: &run,
        };
        let found = extractor
            .extract(&fs, &root, &PathFragment::create("gen.h"))
            .unwrap();
        assert_eq!(found[0].path, "dep.h");
        let failing = |_: &[String]| -> io::Result<()> { Err(io::Error::other("boom")) };
        let extractor = GrepIncludesExtractor {
            grep_includes: "g".into(),
            file_type: "c++",
            run: &failing,
        };
        assert!(extractor
            .extract(&fs, &root, &PathFragment::create("gen.h"))
            .is_err());
        // No scratch file is left behind after a successful or failed run.
        let leftovers = fs
            .readdir(&root.get_relative_str("zel-grepped_includes_c++"))
            .unwrap();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn hint_edge_cases_fail_closed_or_expand_all() {
        let fs = InMemoryFileSystem::default();
        for dir in [
            "/w/third_party/a/include",
            "/w/third_party/b/include",
            "/w/third_party/a/impl",
            "/w/third_party/b/impl",
            "/w/third_party/wrapper",
        ] {
            fs.create_directory_and_parents(&PathFragment::create(dir))
                .unwrap();
        }
        for (path, content) in [
            ("/w/src.cc", b"".as_slice()),
            ("/w/third_party/a/impl/x.h", b"".as_slice()),
            ("/w/third_party/b/impl/y.h", b"".as_slice()),
            (
                "/w/third_party/wrapper/x.h",
                b"#include_next <x.h>\n".as_slice(),
            ),
        ] {
            fs.write_file(&PathFragment::create(path), content).unwrap();
        }
        let root = PathFragment::create("/w");
        let roots = vec![PathFragment::create("src.cc")];
        let inputs: Vec<_> = [
            "src.cc",
            "third_party/a/impl/x.h",
            "third_party/b/impl/y.h",
            "third_party/wrapper/x.h",
        ]
        .into_iter()
        .map(PathFragment::create)
        .collect();
        let hints = IncludeHints::parse("path (third_party/[^/]+)/include \\1/impl *.h\n").unwrap();
        let argv = vec![
            "cc".into(),
            "-Ithird_party/a/include".into(),
            "-Ithird_party/b/include".into(),
        ];
        let found = scan_transitive_includes_with(
            &fs,
            &root,
            &argv,
            &roots,
            &inputs,
            &hints,
            &LocalIncludeExtractor,
        )
        .unwrap();
        assert!(found.contains(&PathFragment::create("third_party/a/impl/x.h")));
        assert!(found.contains(&PathFragment::create("third_party/b/impl/y.h")));

        // include_next from a hinted header has no known search-path origin.
        let hints = IncludeHints::parse("path (third_party/wrapper) \\1 *.h\n").unwrap();
        let argv = vec!["cc".into(), "-Ithird_party/wrapper".into()];
        assert!(scan_transitive_includes_with(
            &fs,
            &root,
            &argv,
            &roots,
            &inputs,
            &hints,
            &LocalIncludeExtractor,
        )
        .is_err());

        // Alternations are anchored as a whole.
        let hints =
            IncludeHints::parse("file third_party/lib|third_party/lib/api\\.h third_party/x *.h\n")
                .unwrap();
        assert!(hints.rules[0].pattern.full_match("third_party/lib/api.h"));
    }

    #[test]
    fn hint_directory_symlinks_fail_closed() {
        let fs = InMemoryFileSystem::default();
        fs.create_directory_and_parents(&PathFragment::create("/w/third_party/lib"))
            .unwrap();
        fs.create_symbolic_link(
            &PathFragment::create("/w/third_party/lib/loop"),
            &PathFragment::create("/w/third_party/lib"),
        )
        .unwrap();
        let hints = IncludeHints::parse("path (third_party/lib) \\1 *.h\n").unwrap();
        let argv = vec!["cc".into(), "-Ithird_party/lib".into()];
        let roots = vec![PathFragment::create("src.cc")];
        fs.write_file(&PathFragment::create("/w/src.cc"), b"")
            .unwrap();
        assert!(scan_transitive_includes_with(
            &fs,
            &PathFragment::create("/w"),
            &argv,
            &roots,
            &roots,
            &hints,
            &LocalIncludeExtractor,
        )
        .is_err());
    }

    #[test]
    fn path_hints_match_absolute_search_dirs_under_execroot() {
        let fs = InMemoryFileSystem::default();
        fs.create_directory_and_parents(&PathFragment::create("/w/third_party/lib/impl"))
            .unwrap();
        fs.write_file(&PathFragment::create("/w/third_party/lib/impl/a.h"), b"")
            .unwrap();
        let hints = IncludeHints::parse("path (third_party/lib) \\1/impl *.h\n").unwrap();
        let paths = compiler_search_paths(&["cc".into(), "-I/w/third_party/lib".into()]).unwrap();
        let found = hints
            .path_hints(&fs, &PathFragment::create("/w"), &paths)
            .unwrap();
        assert_eq!(
            found,
            vec![PathFragment::create("third_party/lib/impl/a.h")]
        );
    }

    #[test]
    fn hints_cover_computed_includes_and_remote_validates_locally() {
        let fs = InMemoryFileSystem::default();
        fs.create_directory_and_parents(&PathFragment::create("/w/third_party/lib"))
            .unwrap();
        for (path, content) in [
            (
                "/w/src.cc",
                b"#include \"third_party/lib/api.h\"\n".as_slice(),
            ),
            (
                "/w/third_party/lib/api.h",
                b"#define H \"impl.h\"\n#include H\n".as_slice(),
            ),
            ("/w/third_party/lib/impl.h", b"".as_slice()),
        ] {
            fs.write_file(&PathFragment::create(path), content).unwrap();
        }
        let root = PathFragment::create("/w");
        let roots = vec![PathFragment::create("src.cc")];
        let inputs: Vec<_> = ["src.cc", "third_party/lib/api.h", "third_party/lib/impl.h"]
            .into_iter()
            .map(PathFragment::create)
            .collect();
        let argv = vec!["cc".into(), "-I.".into()];
        // Without hints, the computed include fails closed.
        assert!(scan_transitive_includes(&fs, &root, &argv, &roots, &inputs).is_err());
        // A matching file hint supplies the dependency and allows pruning to proceed.
        let hints =
            IncludeHints::parse("file third_party/lib/api\\.h third_party/lib impl.h\n").unwrap();
        let found = scan_transitive_includes_with(
            &fs,
            &root,
            &argv,
            &roots,
            &inputs,
            &hints,
            &LocalIncludeExtractor,
        )
        .unwrap();
        assert!(found.contains(&PathFragment::create("third_party/lib/impl.h")));
        // Delegated extraction still fails closed on computed includes in locally readable files.
        let remote = FixedExtractor;
        let extractor = ThresholdIncludeExtractor {
            threshold: 0,
            remote: &remote,
            parse_readable_locally: true,
        };
        assert!(scan_transitive_includes_with(
            &fs,
            &root,
            &argv,
            &roots,
            &inputs,
            &IncludeHints::empty(),
            &extractor,
        )
        .is_err());
    }

    #[test]
    fn non_utf8_sources_are_scanned_and_unapplied_file_hints_do_not_cover() {
        let fs = InMemoryFileSystem::default();
        fs.create_directory_and_parents(&PathFragment::create("/w"))
            .unwrap();
        fs.write_file(
            &PathFragment::create("/w/a.h"),
            b"// caf\xe9\n#include \"b.h\"\n",
        )
        .unwrap();
        // Undecodable sources fail closed.
        assert!(LocalIncludeExtractor
            .extract(
                &fs,
                &PathFragment::create("/w"),
                &PathFragment::create("a.h"),
            )
            .is_err());
        let hints = IncludeHints::parse("file third_party/lib/.* elsewhere/dir *.h\n").unwrap();
        assert!(!hints.covers(&PathFragment::create("third_party/lib/a.h")));
        let hints = IncludeHints::parse("file third_party/lib/.* third_party/dir *.h\n").unwrap();
        assert!(hints.covers(&PathFragment::create("third_party/lib/a.h")));
        assert!(!hints.covers(&PathFragment::create("other/a.h")));
        let hints = IncludeHints::parse("file third_party/lib/.* third_party/../x *.h\n").unwrap();
        assert!(!hints.covers(&PathFragment::create("third_party/lib/a.h")));
    }

    #[test]
    fn hint_group_references_and_roots_are_validated() {
        assert!(IncludeHints::parse("path (third_party/lib) third_party/\\2/impl *.h\n").is_err());
        assert!(IncludeHints::parse("path (third_party/lib) \\1/impl *.h\n").is_ok());
        assert!(IncludeHints::parse("include_quote src\\.cc weird$name.h\n").is_ok());
        let literal = IncludeHints::parse("include_quote src\\.cc a\\b.h\n").unwrap();
        assert_eq!(
            literal.inclusion_hints(&PathFragment::create("src.cc"))[0].path,
            "a\\b.h"
        );
        assert!(IncludeHints::parse("path third_party/(?:a|b) third_party *.h\n").is_ok());
        assert_eq!(capture_group_count("(a)(?:b)(?<n>c)[(]\\(x"), 2);
        assert!(is_under_third_party("third_party"));
        assert!(is_under_third_party("third_party/x"));
        assert!(!is_under_third_party("third_partyx"));
    }
}
