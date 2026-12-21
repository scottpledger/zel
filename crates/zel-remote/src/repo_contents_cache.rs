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

//! `--experimental_remote_repo_contents_cache`: stores the contents of reproducible external
//! repositories in the remote cache and restores them on a later fetch.
//! Mirrors `RemoteRepoContentsCacheImpl`.
//!
//! A repository is an action cache entry for a synthetic command whose salt is the repo's
//! predeclared inputs hash. Its result has one output file (the marker file, `.recorded_inputs`)
//! and one output directory (the repo contents, `repo_contents`).
//!
//! Unlike Bazel, the contents are downloaded eagerly (there is no in-memory overlay file system),
//! and repos with recorded inputs live in a single entry per predeclared inputs hash instead of
//! the chain of intermediate entries: a cached marker file that no longer validates is a miss.

use crate::digest::DigestFn;
use crate::merkle::{flatten_to_local_dir, tree_from_local_dir, BlobSource};
use crate::reapi_client::{ActionMeta, ReapiClient};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use zel_proto::reapi::*;

/// Salts all cache keys; change it whenever previously cached entries may no longer be valid.
const GUID: &str = "06a53d89-9f52-46ed-8064-f7af6ba27769";
const MARKER_FILE_PATH: &str = ".recorded_inputs";
const REPO_DIRECTORY_PATH: &str = "repo_contents";

/// The remote cache of external repository contents.
pub struct RemoteRepoContentsCache {
    client: Arc<ReapiClient>,
    digest_fn: DigestFn,
    /// `--remote_accept_cached`.
    accept_cached: bool,
    /// `--remote_upload_local_results`.
    upload_local_results: bool,
}

impl std::fmt::Debug for RemoteRepoContentsCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteRepoContentsCache")
            .field("accept_cached", &self.accept_cached)
            .field("upload_local_results", &self.upload_local_results)
            .finish()
    }
}

impl RemoteRepoContentsCache {
    pub fn new(
        client: Arc<ReapiClient>,
        digest_fn: DigestFn,
        accept_cached: bool,
        upload_local_results: bool,
    ) -> Self {
        Self {
            client,
            digest_fn,
            accept_cached,
            upload_local_results,
        }
    }

    fn command() -> Command {
        Command {
            // A unique but nonsensical command that is valid on all platforms. It is never
            // executed, but passes the checks an RE backend may apply to commands.
            arguments: vec![GUID.to_string()],
            output_paths: vec![MARKER_FILE_PATH.into(), REPO_DIRECTORY_PATH.into()],
            output_files: vec![MARKER_FILE_PATH.into()],
            output_directories: vec![REPO_DIRECTORY_PATH.into()],
            platform: Some(Platform::default()),
            ..Default::default()
        }
    }

    /// The action for `input_hash`: the hash is embedded as the salt so that the command stays
    /// constant.
    fn action(&self, input_hash: &str) -> (Action, Vec<u8>, Digest) {
        let command_bytes = Self::command().encode_to_vec();
        let action = Action {
            command_digest: Some(self.digest_fn.digest(&command_bytes)),
            input_root_digest: Some(self.digest_fn.digest(&Directory::default().encode_to_vec())),
            platform: Some(Platform::default()),
            salt: input_hash.as_bytes().to_vec(),
            ..Default::default()
        };
        let bytes = action.encode_to_vec();
        let digest = self.digest_fn.digest(&bytes);
        (action, bytes, digest)
    }

    fn meta(repo_name: &str) -> ActionMeta {
        ActionMeta {
            action_id: "repo-contents-cache".into(),
            mnemonic: "RepoContents".into(),
            target_id: repo_name.to_string(),
            cancel: None,
        }
    }

    /// Uploads the freshly fetched repo in `repo_dir`, with its `marker_file`, under
    /// `predeclared_input_hash` (`addToCache`). A no-op unless `--remote_upload_local_results`.
    pub fn add(
        &self,
        repo_name: &str,
        repo_dir: &Path,
        marker_file: &Path,
        predeclared_input_hash: &str,
    ) -> Result<(), String> {
        if !self.upload_local_results {
            return Ok(());
        }
        let meta = Self::meta(repo_name);
        let marker = std::fs::read(marker_file)
            .map_err(|e| format!("Failed to read marker file for repo {repo_name}: {e}"))?;

        let mut blobs: BTreeMap<Digest, BlobSource> = BTreeMap::new();
        let tree = tree_from_local_dir(repo_dir, self.digest_fn, &mut blobs)
            .map_err(|e| format!("Failed to upload repo contents for repo {repo_name}: {e}"))?;
        let tree_bytes = tree.encode_to_vec();
        let tree_digest = self.digest_fn.digest(&tree_bytes);
        blobs.insert(tree_digest.clone(), BlobSource::Bytes(tree_bytes));

        let marker_digest = self.digest_fn.digest(&marker);
        blobs.insert(marker_digest.clone(), BlobSource::Bytes(marker));

        let command_bytes = Self::command().encode_to_vec();
        let command_digest = self.digest_fn.digest(&command_bytes);
        blobs.insert(command_digest, BlobSource::Bytes(command_bytes));
        let (_, action_bytes, action_digest) = self.action(predeclared_input_hash);
        blobs.insert(action_digest.clone(), BlobSource::Bytes(action_bytes));

        let result = ActionResult {
            output_files: vec![OutputFile {
                path: MARKER_FILE_PATH.into(),
                digest: Some(marker_digest),
                ..Default::default()
            }],
            output_directories: vec![OutputDirectory {
                path: REPO_DIRECTORY_PATH.into(),
                tree_digest: Some(tree_digest),
                is_topologically_sorted: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let fail = |e: crate::reapi_client::RemoteError| {
            format!("Failed to upload repo contents to remote cache for repo {repo_name}: {e}")
        };
        self.client
            .ensure_blobs_present(&blobs, &meta)
            .map_err(fail)?;
        self.client
            .update_action_result(&action_digest, &result, &meta)
            .map_err(fail)
    }

    /// Restores the repo cached under `predeclared_input_hash` into `repo_dir` (`lookupCache`).
    ///
    /// `accept_marker` receives the cached marker file content and says whether it is still
    /// valid; a repo that is outdated is a miss and `repo_dir` is left alone. Returns the marker
    /// file content on a hit.
    pub fn lookup(
        &self,
        repo_name: &str,
        repo_dir: &Path,
        predeclared_input_hash: &str,
        accept_marker: &dyn Fn(&str) -> bool,
    ) -> Result<Option<String>, String> {
        if !self.accept_cached {
            return Ok(None);
        }
        let meta = Self::meta(repo_name);
        let fail = |e: crate::reapi_client::RemoteError| {
            format!("Failed to look up repo {repo_name} in the remote repo contents cache: {e}")
        };
        let (_, _, action_digest) = self.action(predeclared_input_hash);
        let Some(result) = self
            .client
            .get_action_result_inlined(&action_digest, &[MARKER_FILE_PATH.to_string()], &meta)
            .map_err(fail)?
        else {
            return Ok(None);
        };
        let marker_file = result
            .output_files
            .iter()
            .find(|f| f.path == MARKER_FILE_PATH);
        let repo_directory = result
            .output_directories
            .iter()
            .find(|d| d.path == REPO_DIRECTORY_PATH);
        let (Some(marker_file), Some(repo_directory)) = (marker_file, repo_directory) else {
            return Ok(None);
        };
        // Inlining is optional, so the marker file may have to be downloaded.
        let marker_bytes = match (&marker_file.digest, marker_file.contents.is_empty()) {
            (_, false) => marker_file.contents.clone(),
            (Some(d), true) if d.size_bytes > 0 => {
                self.client.download_blob(d, &meta).map_err(fail)?
            }
            _ => Vec::new(),
        };
        let marker = String::from_utf8_lossy(&marker_bytes).into_owned();
        if !accept_marker(&marker) {
            return Ok(None);
        }
        let Some(tree_digest) = &repo_directory.tree_digest else {
            return Ok(None);
        };
        let tree_bytes = self
            .client
            .download_blob(tree_digest, &meta)
            .map_err(fail)?;
        let tree = Tree::decode(&tree_bytes)
            .map_err(|e| format!("Corrupted cached repo contents for repo {repo_name}: {e}"))?;
        flatten_to_local_dir(&tree, self.digest_fn, repo_dir, |d| {
            self.client
                .download_blob(d, &meta)
                .map_err(|e| std::io::Error::other(e.to_string()))
        })
        .map_err(|e| {
            let _ = std::fs::remove_dir_all(repo_dir);
            format!("Failed to download repo {repo_name} from the remote repo contents cache: {e}")
        })?;
        Ok(Some(marker))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_server::FakeReapiServer;
    use crate::grpc::Channel;
    use crate::reapi_client::ReapiConfig;

    fn cache(server: &FakeReapiServer, accept: bool, upload: bool) -> RemoteRepoContentsCache {
        let client = ReapiClient::new(
            Arc::new(Channel::new(server.connector(), 4, vec![])),
            None,
            ReapiConfig::default(),
        );
        RemoteRepoContentsCache::new(Arc::new(client), DigestFn::Sha256, accept, upload)
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("zel-rrcc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn sample_repo(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("pkg/sub")).unwrap();
        std::fs::write(repo.join("BUILD.bazel"), b"# build\n").unwrap();
        std::fs::write(repo.join("pkg/sub/lib.txt"), b"hello repo").unwrap();
        std::fs::write(repo.join("empty"), b"").unwrap();
        let marker = root.join("marker");
        std::fs::write(&marker, b"hash123\nENV:FOO:bar\n").unwrap();
        (repo, marker)
    }

    #[test]
    fn repo_round_trips_through_the_remote_cache() {
        let server = FakeReapiServer::new();
        let root = temp("roundtrip");
        let (repo, marker) = sample_repo(&root);
        let c = cache(&server, true, true);
        c.add("my_repo", &repo, &marker, "hash123").unwrap();

        // A fresh checkout elsewhere gets the same files and the marker back.
        let restored = root.join("restored");
        let got = c
            .lookup("my_repo", &restored, "hash123", &|m| {
                m.contains("ENV:FOO:bar")
            })
            .unwrap();
        assert_eq!(got.as_deref(), Some("hash123\nENV:FOO:bar\n"));
        assert_eq!(
            std::fs::read(restored.join("pkg/sub/lib.txt")).unwrap(),
            b"hello repo"
        );
        assert_eq!(
            std::fs::read(restored.join("BUILD.bazel")).unwrap(),
            b"# build\n"
        );
        assert!(restored.join("empty").exists());

        // Other predeclared input hashes are misses.
        assert!(c
            .lookup("my_repo", &root.join("other"), "other-hash", &|_| true)
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn outdated_marker_is_a_miss_and_leaves_the_directory_alone() {
        let server = FakeReapiServer::new();
        let root = temp("outdated");
        let (repo, marker) = sample_repo(&root);
        let c = cache(&server, true, true);
        c.add("r", &repo, &marker, "h").unwrap();
        let dest = root.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("keep"), b"x").unwrap();
        assert!(c.lookup("r", &dest, "h", &|_| false).unwrap().is_none());
        assert!(dest.join("keep").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn flags_disable_upload_and_lookup() {
        let server = FakeReapiServer::new();
        let root = temp("flags");
        let (repo, marker) = sample_repo(&root);
        // `--remote_upload_local_results=false`: nothing is stored.
        cache(&server, true, false)
            .add("r", &repo, &marker, "h")
            .unwrap();
        assert!(cache(&server, true, true)
            .lookup("r", &root.join("d1"), "h", &|_| true)
            .unwrap()
            .is_none());
        // `--noremote_accept_cached`: lookups never read the cache.
        cache(&server, true, true)
            .add("r", &repo, &marker, "h")
            .unwrap();
        assert!(cache(&server, false, true)
            .lookup("r", &root.join("d2"), "h", &|_| true)
            .unwrap()
            .is_none());
        assert!(cache(&server, true, true)
            .lookup("r", &root.join("d3"), "h", &|_| true)
            .unwrap()
            .is_some());
        let _ = std::fs::remove_dir_all(root);
    }
}
