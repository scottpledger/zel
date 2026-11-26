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
use zel_vfs::{FileSystem, PathFragment};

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
                if let Some(include) = parse_literal_include(operand, include_next)? {
                    includes.push(include);
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix('%') {
            let rest = rest.trim_start();
            let (keyword, operand) = split_word(rest);
            if matches!(keyword, "include" | "import") {
                if let Some(include) = parse_literal_include(operand, false)? {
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
    let declared: HashSet<PathFragment> = inputs.iter().cloned().collect();
    let paths = compiler_search_paths(argv)?;
    let cache = PathExistenceCache::new(fs);
    let mut included = HashSet::new();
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
        let absolute = execroot.get_relative(&current);
        let bytes = fs
            .read_file(&absolute)
            .map_err(|error| IncludeScanError(format!("cannot read {current}: {error}")))?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| IncludeScanError(format!("source is not UTF-8: {current}")))?;
        for directive in parse_include_directives(text)? {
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
        let relative = candidate
            .relative_to(execroot)
            .unwrap_or_else(|_| candidate.clone());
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
}
