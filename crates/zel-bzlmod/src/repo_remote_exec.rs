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

//! The `--experimental_repo_remote_exec` hook (Bazel's `RepositoryRemoteExecutor`). This crate
//! cannot depend on the remote client, so the server registers a factory that turns a command's
//! options into an executor; the result is kept per output base for `rctx.execute` to consult.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use zel_options::parser::ParsedCommandOptions;

/// The outcome of a remote command.
pub struct RemoteExecOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub trait RepoRemoteExecutor: Send + Sync + std::fmt::Debug {
    /// `execute`: `input_files` maps remote paths to local files.
    fn execute(
        &self,
        arguments: &[String],
        input_files: &BTreeMap<String, PathBuf>,
        execution_properties: &BTreeMap<String, String>,
        environment: &BTreeMap<String, String>,
        working_directory: &str,
        timeout: Duration,
    ) -> Result<RemoteExecOutput, String>;
}

/// Stands in for an executor whose options could not be parsed: every execution fails.
#[derive(Debug)]
struct MisconfiguredExecutor(String);

impl RepoRemoteExecutor for MisconfiguredExecutor {
    fn execute(
        &self,
        _arguments: &[String],
        _input_files: &BTreeMap<String, PathBuf>,
        _execution_properties: &BTreeMap<String, String>,
        _environment: &BTreeMap<String, String>,
        _working_directory: &str,
        _timeout: Duration,
    ) -> Result<RemoteExecOutput, String> {
        Err(self.0.clone())
    }
}

/// Builds the executor for a command (`None` without a remote executor); must be cheap.
pub type Factory = fn(&ParsedCommandOptions) -> Result<Option<Arc<dyn RepoRemoteExecutor>>, String>;

static FACTORY: OnceLock<Factory> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<dyn RepoRemoteExecutor>>> {
    static R: OnceLock<Mutex<HashMap<PathBuf, Arc<dyn RepoRemoteExecutor>>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

pub fn set_factory(f: Factory) {
    let _ = FACTORY.set(f);
}

/// Records (or clears) the executor of `output_base` for the command with `parsed` options.
pub(crate) fn configure(output_base: &Path, parsed: &ParsedCommandOptions) {
    let enabled = parsed
        .get_bool("experimental_repo_remote_exec")
        .unwrap_or(false);
    let executor = match (enabled, FACTORY.get()) {
        // A bad remote option must fail the command rather than silently run it locally.
        (true, Some(f)) => match f(parsed) {
            Ok(e) => e,
            Err(e) => Some(Arc::new(MisconfiguredExecutor(e)) as Arc<dyn RepoRemoteExecutor>),
        },
        _ => None,
    };
    if let Ok(mut m) = registry().lock() {
        match executor {
            Some(e) => {
                m.insert(output_base.to_path_buf(), e);
            }
            None => {
                m.remove(output_base);
            }
        }
    }
}

pub fn get(output_base: &Path) -> Option<Arc<dyn RepoRemoteExecutor>> {
    registry().lock().ok()?.get(output_base).cloned()
}
