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

//! The `--experimental_remote_repo_contents_cache` hook (Bazel's `RemoteRepoContentsCache`
//! interface). This crate cannot depend on the remote client, so the server registers a factory
//! that turns a command's options into an implementation; the factory's result is kept per output
//! base for the repo fetcher to consult.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use zel_options::parser::ParsedCommandOptions;

pub trait RemoteRepoContentsCache: Send + Sync + std::fmt::Debug {
    /// `addToCache`: stores a freshly fetched reproducible repo.
    fn add_to_cache(
        &self,
        repo_name: &str,
        repo_dir: &Path,
        marker_file: &Path,
        predeclared_input_hash: &str,
    ) -> Result<(), String>;

    /// `lookupCache`: restores a cached repo into `repo_dir` when its marker file is accepted by
    /// `accept_marker`, returning the marker content.
    fn lookup_cache(
        &self,
        repo_name: &str,
        repo_dir: &Path,
        predeclared_input_hash: &str,
        accept_marker: &dyn Fn(&str) -> bool,
    ) -> Result<Option<String>, String>;
}

/// Builds the cache for a command; must be cheap (connect lazily).
pub type Factory =
    fn(&ParsedCommandOptions) -> Result<Option<Arc<dyn RemoteRepoContentsCache>>, String>;

static FACTORY: OnceLock<Factory> = OnceLock::new();
static ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Records `--experimental_remote_repo_contents_cache`, a startup option, from the server's
/// startup arguments (`--flag`, `--flag=<bool>` or `--noflag`; the last one wins).
pub fn set_enabled_from_startup_options(startup: &[String]) {
    let mut on = false;
    for a in startup {
        match a.as_str() {
            "--experimental_remote_repo_contents_cache"
            | "--experimental_remote_repo_contents_cache=true"
            | "--experimental_remote_repo_contents_cache=yes"
            | "--experimental_remote_repo_contents_cache=1" => on = true,
            "--noexperimental_remote_repo_contents_cache"
            | "--experimental_remote_repo_contents_cache=false"
            | "--experimental_remote_repo_contents_cache=no"
            | "--experimental_remote_repo_contents_cache=0" => on = false,
            _ => {}
        }
    }
    ENABLED.store(on, std::sync::atomic::Ordering::SeqCst);
}

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<dyn RemoteRepoContentsCache>>> {
    static R: OnceLock<Mutex<HashMap<PathBuf, Arc<dyn RemoteRepoContentsCache>>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

pub fn set_factory(f: Factory) {
    let _ = FACTORY.set(f);
}

/// Records (or clears) the cache of `output_base` for the command with `parsed` options.
pub(crate) fn configure(output_base: &Path, parsed: &ParsedCommandOptions) {
    let cache = match (
        ENABLED.load(std::sync::atomic::Ordering::SeqCst),
        FACTORY.get(),
    ) {
        (true, Some(f)) => f(parsed).ok().flatten(),
        _ => None,
    };
    if let Ok(mut m) = registry().lock() {
        match cache {
            Some(c) => {
                m.insert(output_base.to_path_buf(), c);
            }
            None => {
                m.remove(output_base);
            }
        }
    }
}

pub fn get(output_base: &Path) -> Option<Arc<dyn RemoteRepoContentsCache>> {
    registry().lock().ok()?.get(output_base).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_flag_last_occurrence_wins() {
        let enabled = |a: &[&str]| {
            let v: Vec<String> = a.iter().map(ToString::to_string).collect();
            set_enabled_from_startup_options(&v);
            ENABLED.load(std::sync::atomic::Ordering::SeqCst)
        };
        assert!(!enabled(&[]));
        assert!(enabled(&["--experimental_remote_repo_contents_cache"]));
        assert!(!enabled(&[
            "--experimental_remote_repo_contents_cache",
            "--noexperimental_remote_repo_contents_cache"
        ]));
        assert!(enabled(&["--experimental_remote_repo_contents_cache=true"]));
        assert!(!enabled(&[]));
    }
}
