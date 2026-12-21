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

//! The `--experimental_remote_downloader` hook. This crate cannot depend on the remote client,
//! so the server registers a factory that turns a command's options into a [`RemoteDownloader`];
//! the result is kept per output base for the download manager to consult.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use zel_options::parser::ParsedCommandOptions;

/// One download handed to the remote downloader.
#[derive(Debug, Default, Clone)]
pub struct RemoteFetch {
    pub urls: Vec<String>,
    pub headers: BTreeMap<String, Vec<String>>,
    /// Per-URL credential headers, parallel to `urls`; empty unless the downloader asked for them.
    pub url_credentials: Vec<Vec<(String, String)>>,
    /// The expected checksum as a Subresource Integrity string.
    pub checksum_sri: Option<String>,
    pub canonical_id: String,
    pub context: String,
}

pub trait RemoteDownloader: Send + Sync + std::fmt::Debug {
    /// Fetches the file through the remote downloader and returns its content.
    fn download(&self, fetch: &RemoteFetch) -> Result<Vec<u8>, String>;
    /// `--experimental_remote_downloader_local_fallback`.
    fn local_fallback(&self) -> bool;
    /// `--experimental_remote_downloader_propagate_credentials`.
    fn propagate_credentials(&self) -> bool;
}

pub type Factory = fn(&ParsedCommandOptions) -> Result<Option<Arc<dyn RemoteDownloader>>, String>;

static FACTORY: OnceLock<Factory> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<dyn RemoteDownloader>>> {
    static R: OnceLock<Mutex<HashMap<PathBuf, Arc<dyn RemoteDownloader>>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

pub fn set_factory(f: Factory) {
    let _ = FACTORY.set(f);
}

/// Records (or clears) the remote downloader of `output_base` for the command with `parsed`
/// options.
pub(crate) fn configure(output_base: &Path, parsed: &ParsedCommandOptions) {
    let enabled = parsed
        .get_str("experimental_remote_downloader")
        .is_some_and(|s| !s.is_empty());
    let downloader = match (enabled, FACTORY.get()) {
        (true, Some(f)) => f(parsed).ok().flatten(),
        _ => None,
    };
    if let Ok(mut m) = registry().lock() {
        match downloader {
            Some(d) => {
                m.insert(output_base.to_path_buf(), d);
            }
            None => {
                m.remove(output_base);
            }
        }
    }
}

pub fn get(output_base: &Path) -> Option<Arc<dyn RemoteDownloader>> {
    registry().lock().ok()?.get(output_base).cloned()
}
