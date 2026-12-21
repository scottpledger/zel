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

//! Connects `--experimental_remote_downloader` to the Remote Asset client: the download manager
//! (zel-bzlmod) only sees the `RemoteDownloader` trait.

use crate::exec_phase::ParsedSource;
use std::sync::{Arc, OnceLock};
use zel_bzlmod::remote_downloader::{RemoteDownloader, RemoteFetch};
use zel_options::parser::ParsedCommandOptions;
use zel_remote::options::RemoteOptions;
use zel_remote::remote_downloader::{FetchParams, RemoteDownloader as Client};

/// Registers the factory with the download manager (idempotent).
pub(crate) fn install() {
    zel_bzlmod::remote_downloader::set_factory(factory);
}

fn factory(parsed: &ParsedCommandOptions) -> Result<Option<Arc<dyn RemoteDownloader>>, String> {
    let options = RemoteOptions::from_source(&ParsedSource {
        parsed,
        digest_function: Some(
            zel_exec::digest::server_digest_function()
                .name()
                .replace('-', ""),
        ),
    })?;
    if options.remote_downloader.is_none() {
        return Ok(None);
    }
    Ok(Some(Arc::new(LazyDownloader {
        options,
        client: OnceLock::new(),
    })))
}

/// Connects on first use, so commands that never download do not pay for it.
struct LazyDownloader {
    options: RemoteOptions,
    client: OnceLock<Result<Option<Client>, String>>,
}

impl std::fmt::Debug for LazyDownloader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LazyDownloader")
    }
}

impl RemoteDownloader for LazyDownloader {
    fn download(&self, fetch: &RemoteFetch) -> Result<Vec<u8>, String> {
        let client = self
            .client
            .get_or_init(|| self.options.build_downloader("remote-downloader"))
            .as_ref()
            .map_err(Clone::clone)?
            .as_ref()
            .ok_or_else(|| {
                "--experimental_remote_downloader requires a gRPC --remote_cache".to_string()
            })?;
        client
            .download(&FetchParams {
                urls: fetch.urls.clone(),
                headers: fetch.headers.clone(),
                url_credentials: fetch.url_credentials.clone(),
                checksum_sri: fetch.checksum_sri.clone(),
                canonical_id: fetch.canonical_id.clone(),
                context: fetch.context.clone(),
            })
            .map_err(|e| e.to_string())
    }

    fn falls_back_locally(&self) -> bool {
        self.options.remote_downloader_local_fallback
    }

    fn sends_credentials(&self) -> bool {
        self.options.remote_downloader_propagate_credentials
    }
}
