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

//! Windows local environment provider (`WindowsLocalEnvProvider.java`), case-insensitive
//! environment variable merging (`PATH`/`Path`, `SystemRoot`, `COMSPEC`, `PATHEXT`), and
//! `PATHEXT` / `BAZEL_SH` executable resolution.
//!
//! All helpers are platform-independent so unit tests exercise the Windows logic on Linux, macOS,
//! and Windows alike.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub use zel_sandbox::sandbox::rewrite_windows_local_env;

/// Default Windows `PATHEXT` when unset in the environment.
pub const DEFAULT_WINDOWS_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// Well-known MSYS2 / Git Bash install locations checked when `BAZEL_SH` is unset and `bash.exe`
/// is not found on `PATH`.
pub const WELL_KNOWN_WINDOWS_BASH_PATHS: &[&str] = &[
    r"C:\msys64\usr\bin\bash.exe",
    r"C:\Program Files\Git\bin\bash.exe",
    r"C:\Program Files\Git\usr\bin\bash.exe",
];

/// Case-insensitive lookup in an environment map, preferring an exact-case hit when present.
pub fn lookup_env_ci<'a>(
    env: &'a BTreeMap<String, String>,
    key: &str,
) -> Option<(&'a str, &'a str)> {
    if let Some((k, v)) = env.get_key_value(key) {
        return Some((k.as_str(), v.as_str()));
    }
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(k, v)| (k.as_str(), v.as_str()))
}

/// Inserts `(key, value)` into `env`, removing any differently-cased variant of `key` so Windows
/// environment blocks never contain duplicate keys such as both `Path` and `PATH`.
pub fn insert_env_ci(env: &mut BTreeMap<String, String>, key: &str, value: String) {
    let dups: Vec<String> = env
        .keys()
        .filter(|k| k.eq_ignore_ascii_case(key) && k.as_str() != key)
        .cloned()
        .collect();
    for d in dups {
        env.remove(&d);
    }
    env.insert(key.to_string(), value);
}

/// Removes all entries in `env` whose key matches `key` ASCII case-insensitively.
pub fn remove_env_ci(env: &mut BTreeMap<String, String>, key: &str) {
    let keys: Vec<String> = env
        .keys()
        .filter(|k| k.eq_ignore_ascii_case(key))
        .cloned()
        .collect();
    for k in keys {
        env.remove(&k);
    }
}

fn canonical_windows_key(key: &str) -> &str {
    if key.eq_ignore_ascii_case("PATH") {
        "PATH"
    } else {
        key
    }
}

/// Merges `overlay` onto `base` with Windows case-insensitive key semantics, canonicalizing `Path`
/// / `path` variants to `PATH` and ensuring overlay values cleanly replace any differently-cased
/// entry from `base`.
pub fn merge_windows_env(
    base: &BTreeMap<String, String>,
    overlay: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in base {
        let canon = canonical_windows_key(k);
        if canon == "PATH" {
            if k == "PATH" || lookup_env_ci(&out, "PATH").is_none() {
                insert_env_ci(&mut out, "PATH", v.clone());
            }
        } else {
            insert_env_ci(&mut out, canon, v.clone());
        }
    }
    for (k, v) in overlay {
        let canon = canonical_windows_key(k);
        if canon == "PATH" {
            if k == "PATH" || overlay.get("PATH").is_none() {
                insert_env_ci(&mut out, "PATH", v.clone());
            }
        } else {
            insert_env_ci(&mut out, canon, v.clone());
        }
    }
    out
}

/// Resolves fixed, inherited, and unset environment variables against `client_env`.
/// On Windows (`is_windows == true`), variable matching, deduplication (`PATH`/`Path`), and
/// unsetting are performed case-insensitively.
pub fn resolve_spawn_env_for_os(
    fixed: &BTreeMap<String, String>,
    inherited: &BTreeSet<String>,
    unset: &BTreeSet<String>,
    client_env: &BTreeMap<String, String>,
    is_windows: bool,
) -> BTreeMap<String, String> {
    if !is_windows {
        return zel_util::action_env::ActionEnvironment::create(
            fixed.clone(),
            inherited.clone(),
            unset.clone(),
        )
        .resolved(client_env);
    }
    let mut out = merge_windows_env(&BTreeMap::new(), fixed);
    for var in inherited {
        if let Some((_, val)) = lookup_env_ci(client_env, var) {
            let key = canonical_windows_key(var);
            insert_env_ci(&mut out, key, val.to_string());
        }
    }
    for u in unset {
        remove_env_ci(&mut out, u);
    }
    out
}

/// Extracts inherited variables actually present in `client_env` for `ActionCacheChecker`.
/// Uses case-insensitive lookup when `is_windows == true`.
pub fn used_client_env_for_os(
    inherited: &BTreeSet<String>,
    client_env: &BTreeMap<String, String>,
    is_windows: bool,
) -> BTreeMap<String, String> {
    if !is_windows {
        return inherited
            .iter()
            .filter_map(|k| client_env.get(k).map(|v| (k.clone(), v.clone())))
            .collect();
    }
    let mut out = BTreeMap::new();
    for k in inherited {
        if let Some((_, v)) = lookup_env_ci(client_env, k) {
            out.insert(k.clone(), v.to_string());
        }
    }
    out
}

/// Parses `PATHEXT` from `env` (case-insensitive lookup), defaulting to [`DEFAULT_WINDOWS_PATHEXT`].
/// Returned extensions are normalized with a leading `.` and deduplicated case-insensitively while
/// preserving original priority order.
pub fn parse_pathext(env: &BTreeMap<String, String>) -> Vec<String> {
    let raw = lookup_env_ci(env, "PATHEXT")
        .map(|(_, v)| v)
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(DEFAULT_WINDOWS_PATHEXT);
    let mut exts = Vec::new();
    for tok in raw.split(';') {
        let t = tok.trim();
        if t.is_empty() {
            continue;
        }
        let normalized = if t.starts_with('.') {
            t.to_ascii_lowercase()
        } else {
            format!(".{}", t.to_ascii_lowercase())
        };
        if !exts.iter().any(|e: &String| e == &normalized) {
            exts.push(normalized);
        }
    }
    if exts.is_empty() {
        return vec![
            ".com".to_string(),
            ".exe".to_string(),
            ".bat".to_string(),
            ".cmd".to_string(),
        ];
    }
    exts
}

fn has_matching_pathext(program: &str, exts: &[String]) -> bool {
    let lower = program.to_ascii_lowercase();
    exts.iter().any(|ext| lower.ends_with(ext.as_str()))
}

fn probe_windows_candidate(
    base: &str,
    exts: &[String],
    is_file: &mut impl FnMut(&str) -> bool,
) -> Option<String> {
    if is_file(base) {
        return Some(base.to_string());
    }
    if !has_matching_pathext(base, exts) {
        for ext in exts {
            let cand = format!("{base}{ext}");
            if is_file(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

/// Resolves a Windows executable name or path using `PATH` (case-insensitive `PATH`/`Path`) and
/// `PATHEXT` (`.com`, `.exe`, `.bat`, `.cmd`, ...), using `is_file` to test candidate existence.
pub fn resolve_windows_executable_with(
    program: &str,
    env: &BTreeMap<String, String>,
    mut is_file: impl FnMut(&str) -> bool,
) -> Option<String> {
    let trimmed = program.trim().trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    let exts = parse_pathext(env);
    if trimmed.contains('/') || trimmed.contains('\\') {
        let win_path = trimmed.replace('/', "\\");
        return probe_windows_candidate(&win_path, &exts, &mut is_file);
    }

    let path_val = lookup_env_ci(env, "PATH").map(|(_, v)| v)?;
    for raw_dir in path_val.split(';') {
        let dir = raw_dir.trim().trim_matches('"');
        if dir.is_empty() {
            continue;
        }
        let dir_win = dir.trim_end_matches(['/', '\\']).replace('/', "\\");
        let base = format!(r"{dir_win}\{trimmed}");
        if let Some(found) = probe_windows_candidate(&base, &exts, &mut is_file) {
            return Some(found);
        }
    }
    None
}

/// Resolves a Windows executable on the local filesystem using `PATH` and `PATHEXT`.
pub fn resolve_windows_executable(
    program: &str,
    env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    resolve_windows_executable_with(program, env, |p| Path::new(p).is_file()).map(PathBuf::from)
}

fn strip_windows_verbatim_prefix(p: &str) -> &str {
    p.strip_prefix(r"\\?\")
        .or_else(|| p.strip_prefix(r"\??\"))
        .unwrap_or(p)
}

/// Resolves the Windows Bash executable (`BAZEL_SH` / `--shell_executable` / `PATH` / MSYS2 /
/// Git Bash), skipping the Windows `System32\bash.exe` WSL launcher shim.
pub fn resolve_bazel_sh_with(
    explicit_shell: Option<&str>,
    client_env: &BTreeMap<String, String>,
    host_bazel_sh: Option<&str>,
    mut is_file: impl FnMut(&str) -> bool,
) -> String {
    if let Some(sh) = explicit_shell.map(str::trim).filter(|s| !s.is_empty()) {
        return strip_windows_verbatim_prefix(sh.trim_matches('"')).replace('/', "\\");
    }
    let client_sh_entry = lookup_env_ci(client_env, "BAZEL_SH");
    let explicit_env = client_sh_entry
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            if client_sh_entry.is_some() {
                None
            } else {
                host_bazel_sh.map(str::trim).filter(|s| !s.is_empty())
            }
        });
    if let Some(sh) = explicit_env {
        return strip_windows_verbatim_prefix(sh.trim_matches('"')).replace('/', "\\");
    }

    if let Some((_, path_val)) = lookup_env_ci(client_env, "PATH") {
        for raw_dir in path_val.split(';') {
            let dir = raw_dir.trim().trim_matches('"');
            if dir.is_empty() {
                continue;
            }
            let dir_win = dir.trim_end_matches(['/', '\\']).replace('/', "\\");
            if dir_win.to_ascii_lowercase().ends_with(r"\system32") {
                continue;
            }
            let candidate = format!(r"{dir_win}\bash.exe");
            if is_file(&candidate) {
                return candidate;
            }
        }
    }

    for &wk in WELL_KNOWN_WINDOWS_BASH_PATHS {
        if is_file(wk) {
            return wk.to_string();
        }
    }
    "bash.exe".to_string()
}

/// Windows has no `/bin/bash`: genrules and `run_shell` actions are analyzed with that default
/// shell path, so swap it for the resolved Windows Bash (`BAZEL_SH` in the command's client
/// environment / `PATH` / Git Bash) when the spawn runs locally. Other `argv[0]` values, and
/// spawns where no real bash is found, are left alone.
pub fn resolve_posix_shell_argv0(argv: &mut [String], client_env: &BTreeMap<String, String>) {
    if !cfg!(windows) {
        return;
    }
    if let Some(arg0) = argv.first_mut() {
        if arg0 == "/bin/bash" || arg0 == "/bin/sh" {
            let sh = resolve_bazel_sh_with(None, client_env, None, |p| Path::new(p).is_file());
            // A bare `bash.exe` is only the "nothing found" fallback unless `BAZEL_SH` asked for it.
            let explicit =
                lookup_env_ci(client_env, "BAZEL_SH").is_some_and(|(_, v)| !v.trim().is_empty());
            if sh != "bash.exe" || explicit {
                *arg0 = sh;
            }
        }
    }
}

/// Resolves the Windows Bash executable on the local filesystem.
pub fn resolve_bazel_sh(
    explicit_shell: Option<&str>,
    client_env: &BTreeMap<String, String>,
) -> String {
    let host_sh = std::env::var("BAZEL_SH").ok();
    resolve_bazel_sh_with(explicit_shell, client_env, host_sh.as_deref(), |p| {
        Path::new(p).is_file()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_local_env_provider_tmp_temp_and_system_vars() {
        let mut spawn_env = BTreeMap::new();
        spawn_env.insert("TMP".to_string(), "C:/wrong/tmp".to_string());
        spawn_env.insert("TEMP".to_string(), "C:/wrong/temp".to_string());
        spawn_env.insert("Path".to_string(), r"C:\tools".to_string());

        let mut client_env = BTreeMap::new();
        client_env.insert(
            "TEMP".to_string(),
            "C:/Users/dev/AppData/Local/Temp".to_string(),
        );
        client_env.insert("SystemRoot".to_string(), r"C:\Windows".to_string());
        client_env.insert(
            "ComSpec".to_string(),
            r"C:\Windows\System32\cmd.exe".to_string(),
        );
        client_env.insert("PATHEXT".to_string(), ".COM;.EXE;.BAT;.CMD".to_string());

        let out = rewrite_windows_local_env(&spawn_env, &client_env, "C:/Fallback");
        assert_eq!(out["TMP"], r"C:\Users\dev\AppData\Local\Temp");
        assert_eq!(out["TEMP"], r"C:\Users\dev\AppData\Local\Temp");
        assert_eq!(out["PATH"], r"C:\tools");
        assert!(!out.contains_key("Path"));
        assert_eq!(out["SystemRoot"], r"C:\Windows");
        assert_eq!(out["COMSPEC"], r"C:\Windows\System32\cmd.exe");
        assert_eq!(out["PATHEXT"], ".COM;.EXE;.BAT;.CMD");
    }

    #[test]
    fn case_insensitive_env_merge_and_spawn_env_resolution() {
        let mut base = BTreeMap::new();
        base.insert("Path".to_string(), r"C:\base".to_string());
        base.insert("SystemRoot".to_string(), r"C:\Windows".to_string());
        base.insert("FOO".to_string(), "base".to_string());

        let mut overlay = BTreeMap::new();
        overlay.insert("PATH".to_string(), r"C:\overlay".to_string());
        overlay.insert("foo".to_string(), "overlay".to_string());

        let merged = merge_windows_env(&base, &overlay);
        assert_eq!(merged.get("PATH").map(String::as_str), Some(r"C:\overlay"));
        assert!(!merged.contains_key("Path"));
        assert_eq!(merged.get("foo").map(String::as_str), Some("overlay"));
        assert!(!merged.contains_key("FOO"));
        assert_eq!(
            merged.get("SystemRoot").map(String::as_str),
            Some(r"C:\Windows")
        );

        // resolve_spawn_env_for_os inherits `Path` when `PATH` is requested and unsets case-insensitively.
        let mut fixed = BTreeMap::new();
        fixed.insert("Path".to_string(), r"C:\fixed".to_string());
        fixed.insert("REMOVE_ME".to_string(), "bye".to_string());
        let inherited = BTreeSet::from(["PATH".to_string(), "SYSTEMROOT".to_string()]);
        let unset = BTreeSet::from(["remove_me".to_string()]);
        let mut client = BTreeMap::new();
        client.insert("Path".to_string(), r"C:\client\bin".to_string());
        client.insert("SystemRoot".to_string(), r"C:\Windows".to_string());

        let resolved = resolve_spawn_env_for_os(&fixed, &inherited, &unset, &client, true);
        assert_eq!(
            resolved.get("PATH").map(String::as_str),
            Some(r"C:\client\bin")
        );
        assert!(!resolved.contains_key("Path"));
        assert_eq!(
            resolved.get("SYSTEMROOT").map(String::as_str),
            Some(r"C:\Windows")
        );
        assert!(!resolved.contains_key("REMOVE_ME"));

        let used = used_client_env_for_os(&inherited, &client, true);
        assert_eq!(used.get("PATH").map(String::as_str), Some(r"C:\client\bin"));
        assert_eq!(
            used.get("SYSTEMROOT").map(String::as_str),
            Some(r"C:\Windows")
        );
    }

    #[test]
    fn pathext_parsing_and_windows_executable_resolution() {
        let mut env = BTreeMap::new();
        assert_eq!(parse_pathext(&env), vec![".com", ".exe", ".bat", ".cmd"]);
        env.insert(
            "PathExt".to_string(),
            " .EXE ; CMD ; .exe ; .BAT ".to_string(),
        );
        assert_eq!(parse_pathext(&env), vec![".exe", ".cmd", ".bat"]);

        env.insert(
            "Path".to_string(),
            r#""C:\Tools\Bin";D:\Scripts\"#.to_string(),
        );
        let existing: BTreeSet<&str> = BTreeSet::from([
            r"C:\Tools\Bin\tool.exe",
            r"D:\Scripts\helper.cmd",
            r"C:\Custom\run.bat",
        ]);
        let check = |p: &str| existing.contains(p);

        assert_eq!(
            resolve_windows_executable_with("tool", &env, check).as_deref(),
            Some(r"C:\Tools\Bin\tool.exe")
        );
        assert_eq!(
            resolve_windows_executable_with("helper", &env, check).as_deref(),
            Some(r"D:\Scripts\helper.cmd")
        );
        assert_eq!(
            resolve_windows_executable_with("C:/Custom/run", &env, check).as_deref(),
            Some(r"C:\Custom\run.bat")
        );
        assert_eq!(
            resolve_windows_executable_with("missing", &env, check),
            None
        );
    }

    #[test]
    fn bazel_sh_resolution_precedence_and_wsl_shim_skip() {
        let mut client = BTreeMap::new();
        client.insert(
            "Path".to_string(),
            r"C:\Windows\System32;C:\Git\usr\bin".to_string(),
        );
        let existing: BTreeSet<&str> = BTreeSet::from([
            r"C:\Windows\System32\bash.exe",
            r"C:\Git\usr\bin\bash.exe",
            r"C:\msys64\usr\bin\bash.exe",
        ]);
        let check = |p: &str| existing.contains(p);

        // 1. Explicit --shell_executable wins and normalizes slashes / verbatim prefix.
        assert_eq!(
            resolve_bazel_sh_with(
                Some(r"\\?\D:/msys/usr/bin/bash.exe"),
                &client,
                Some(r"C:\host\bash.exe"),
                check
            ),
            r"D:\msys\usr\bin\bash.exe"
        );

        // 2. Client BAZEL_SH (case-insensitive) wins over host and PATH.
        let mut client_with_sh = client.clone();
        client_with_sh.insert("bazel_sh".to_string(), "C:/custom/bash.exe".to_string());
        assert_eq!(
            resolve_bazel_sh_with(None, &client_with_sh, Some(r"C:\host\bash.exe"), check),
            r"C:\custom\bash.exe"
        );

        // 3. Explicit empty BAZEL_SH in client_env suppresses host BAZEL_SH and searches PATH,
        //    skipping System32\bash.exe.
        let mut client_empty_sh = client.clone();
        client_empty_sh.insert("BAZEL_SH".to_string(), String::new());
        assert_eq!(
            resolve_bazel_sh_with(None, &client_empty_sh, Some(r"C:\host\bash.exe"), check),
            r"C:\Git\usr\bin\bash.exe"
        );

        // 4. When not on PATH, falls back to well-known MSYS2 / Git Bash install paths.
        assert_eq!(
            resolve_bazel_sh_with(None, &BTreeMap::new(), None, check),
            r"C:\msys64\usr\bin\bash.exe"
        );

        // 5. Final fallback when nothing exists on disk.
        assert_eq!(
            resolve_bazel_sh_with(None, &BTreeMap::new(), None, |_| false),
            "bash.exe"
        );
    }
}
