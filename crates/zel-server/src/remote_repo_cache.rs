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

//! Connects `--experimental_remote_repo_contents_cache` to the REAPI client: the repo fetcher
//! (zel-bzlmod) only sees the [`RemoteRepoContentsCache`] trait.

use crate::exec_phase::ParsedSource;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use zel_bzlmod::remote_repo_cache::RemoteRepoContentsCache;
use zel_options::parser::ParsedCommandOptions;
use zel_remote::options::RemoteOptions;
use zel_remote::repo_contents_cache::RemoteRepoContentsCache as Client;

/// Registers the factory with the repo fetcher (idempotent).
pub(crate) fn install() {
    zel_bzlmod::remote_repo_cache::set_factory(factory);
}

fn factory(
    parsed: &ParsedCommandOptions,
) -> Result<Option<Arc<dyn RemoteRepoContentsCache>>, String> {
    let options = RemoteOptions::from_source(&ParsedSource {
        parsed,
        digest_function: Some(
            zel_exec::digest::server_digest_function()
                .name()
                .replace('-', ""),
        ),
    })?;
    // Bazel only uses the repo contents cache with a remote (gRPC) cache.
    if !options.has_remote_cache() || options.is_http_cache() {
        return Ok(None);
    }
    Ok(Some(Arc::new(LazyCache {
        options,
        client: OnceLock::new(),
    })))
}

struct LazyCache {
    options: RemoteOptions,
    client: OnceLock<Result<Client, String>>,
}

impl std::fmt::Debug for LazyCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LazyCache")
    }
}

impl LazyCache {
    fn client(&self) -> Result<&Client, String> {
        self.client
            .get_or_init(|| {
                let client = self
                    .options
                    .build_client("repo-contents-cache")?
                    .ok_or_else(|| "no remote cache is configured".to_string())?;
                Ok(Client::new(
                    Arc::new(client),
                    self.options.digest_fn,
                    self.options.accept_cached,
                    self.options.upload_local_results,
                ))
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

impl RemoteRepoContentsCache for LazyCache {
    fn add_to_cache(
        &self,
        repo_name: &str,
        repo_dir: &Path,
        marker_file: &Path,
        predeclared_input_hash: &str,
    ) -> Result<(), String> {
        self.client()?
            .add(repo_name, repo_dir, marker_file, predeclared_input_hash)
    }

    fn lookup_cache(
        &self,
        repo_name: &str,
        repo_dir: &Path,
        predeclared_input_hash: &str,
        accept_marker: &dyn Fn(&str) -> bool,
    ) -> Result<Option<String>, String> {
        self.client()?
            .lookup(repo_name, repo_dir, predeclared_input_hash, accept_marker)
    }
}
