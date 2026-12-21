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

//! `--experimental_repo_remote_exec`: runs the commands of remotable repository rules
//! (`rctx.execute`) on the remote executor. Mirrors `RemoteRepositoryRemoteExecutor`.

use crate::digest::DigestFn;
use crate::merkle::{BlobSource, MerkleInput, MerkleTreeComputer};
use crate::reapi_client::{ActionMeta, ReapiClient};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use zel_proto::reapi::{
    Action, Command, Digest, EnvironmentVariable, Message as _, Platform, PlatformProperty,
};

/// The outcome of a remote command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteExecResult {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Whether `path` has an execute bit (always false where there is none to read).
fn is_executable(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o100 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// Runs repository-rule commands remotely.
pub struct RepoRemoteExecutor {
    client: Arc<ReapiClient>,
    digest_fn: DigestFn,
    /// `--remote_accept_cached`.
    accept_cached: bool,
}

impl std::fmt::Debug for RepoRemoteExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepoRemoteExecutor")
            .field("accept_cached", &self.accept_cached)
            .finish()
    }
}

impl RepoRemoteExecutor {
    pub fn new(client: Arc<ReapiClient>, digest_fn: DigestFn, accept_cached: bool) -> Self {
        Self {
            client,
            digest_fn,
            accept_cached,
        }
    }

    /// `execute`: `input_files` maps remote paths (relative to the input root) to local files.
    pub fn execute(
        &self,
        arguments: &[String],
        input_files: &BTreeMap<String, PathBuf>,
        execution_properties: &BTreeMap<String, String>,
        environment: &BTreeMap<String, String>,
        working_directory: &str,
        timeout: Duration,
    ) -> Result<RemoteExecResult, String> {
        let platform = (!execution_properties.is_empty()).then(|| {
            let mut properties: Vec<PlatformProperty> = execution_properties
                .iter()
                .map(|(name, value)| PlatformProperty {
                    name: name.clone(),
                    value: value.clone(),
                })
                .collect();
            // Sort by UTF-16 code units (Java String.compareTo).
            properties.sort_by(|a, b| a.name.encode_utf16().cmp(b.name.encode_utf16()));
            Platform { properties }
        });
        // The environment variables must be sorted by name.
        let mut env: Vec<EnvironmentVariable> = environment
            .iter()
            .map(|(name, value)| EnvironmentVariable {
                name: name.clone(),
                value: value.clone(),
            })
            .collect();
        env.sort_by(|a, b| a.name.encode_utf16().cmp(b.name.encode_utf16()));
        let command = Command {
            arguments: arguments.to_vec(),
            environment_variables: env,
            platform: platform.clone(),
            working_directory: working_directory.to_string(),
            ..Default::default()
        };
        let command_bytes = command.encode_to_vec();
        let command_digest = self.digest_fn.digest(&command_bytes);

        let inputs: Vec<MerkleInput> = input_files
            .iter()
            .map(|(remote, local)| MerkleInput::file(remote, local.clone(), is_executable(local)))
            .collect();
        let tree = MerkleTreeComputer::new(self.digest_fn)
            .build(&inputs)
            .map_err(|e| format!("Failed to build the input tree of the remote command: {e}"))?;

        let action = Action {
            command_digest: Some(command_digest.clone()),
            input_root_digest: Some(tree.root_digest.clone()),
            timeout: Some(zel_proto::reapi::Duration {
                seconds: timeout.as_secs() as i64,
                nanos: timeout.subsec_nanos() as i32,
            }),
            do_not_cache: !self.accept_cached,
            platform,
            ..Default::default()
        };
        let action_bytes = action.encode_to_vec();
        let action_digest = self.digest_fn.digest(&action_bytes);
        let meta = ActionMeta {
            action_id: "repo-remote-exec".into(),
            mnemonic: "RepoRemoteExec".into(),
            target_id: arguments.first().cloned().unwrap_or_default(),
            cancel: None,
        };
        let fail = |what: &str, e: crate::reapi_client::RemoteError| {
            format!("Remote repository execution failed ({what}): {e}")
        };

        // Check the action cache first; a cached failure is retried by actually executing.
        let mut result = None;
        let mut cached_failure = false;
        if self.accept_cached {
            let cached = self
                .client
                .get_action_result_inlined(&action_digest, &[], &meta)
                .map_err(|e| fail("action cache lookup", e))?;
            cached_failure = cached.as_ref().is_some_and(|r| r.exit_code != 0);
            result = cached.filter(|r| r.exit_code == 0);
        }
        let result = match result {
            Some(r) => r,
            None => {
                let mut blobs: BTreeMap<Digest, BlobSource> = tree.blobs;
                blobs.insert(command_digest, BlobSource::Bytes(command_bytes));
                blobs.insert(action_digest.clone(), BlobSource::Bytes(action_bytes));
                self.client
                    .ensure_blobs_present_ext(&blobs, &meta, cached_failure)
                    .map_err(|e| fail("upload", e))?;
                let response = self
                    .client
                    .execute(&action_digest, !self.accept_cached, &meta, &mut |_| {})
                    .map_err(|e| fail("execute", e))?;
                response
                    .result
                    .ok_or_else(|| "Remote repository execution returned no result".to_string())?
            }
        };

        let read = |raw: &[u8], digest: &Option<Digest>| -> Result<Vec<u8>, String> {
            match digest {
                Some(d) if raw.is_empty() && d.size_bytes > 0 => self
                    .client
                    .download_blob(d, &meta)
                    .map_err(|e| fail("download of the command output", e)),
                _ => Ok(raw.to_vec()),
            }
        };
        Ok(RemoteExecResult {
            exit_code: result.exit_code,
            stdout: read(&result.stdout_raw, &result.stdout_digest)?,
            stderr: read(&result.stderr_raw, &result.stderr_digest)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_server::FakeReapiServer;
    use zel_proto::reapi::ActionResult;

    fn executor(server: &FakeReapiServer, accept: bool) -> RepoRemoteExecutor {
        let client = server.client(true);
        RepoRemoteExecutor::new(Arc::new(client), DigestFn::Sha256, accept)
    }

    fn echo_executor(server: &FakeReapiServer) {
        server.set_executor(|ctx| {
            let out = ctx.server.put_blob(b"out-from-remote");
            Ok(ActionResult {
                exit_code: 3,
                stdout_digest: Some(out),
                stderr_raw: format!(
                    "{}|{}|{}",
                    ctx.command.arguments.join(" "),
                    ctx.command
                        .environment_variables
                        .iter()
                        .map(|e| format!("{}={}", e.name, e.value))
                        .collect::<Vec<_>>()
                        .join(","),
                    ctx.command.working_directory
                )
                .into_bytes(),
                ..Default::default()
            })
        });
    }

    #[test]
    fn runs_the_command_remotely() {
        let server = FakeReapiServer::new();
        echo_executor(&server);
        let dir = std::env::temp_dir().join(format!("zel-rre-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("in.txt"), b"input").unwrap();
        let inputs = BTreeMap::from([("pkg/in.txt".to_string(), dir.join("in.txt"))]);
        let env = BTreeMap::from([
            ("B".to_string(), "2".to_string()),
            ("A".to_string(), "1".to_string()),
        ]);
        let props = BTreeMap::from([("os".to_string(), "linux".to_string())]);
        let r = executor(&server, true)
            .execute(
                &["tool".into(), "pkg/in.txt".into()],
                &inputs,
                &props,
                &env,
                "wd",
                Duration::from_secs(30),
            )
            .unwrap();
        assert_eq!(r.exit_code, 3);
        assert_eq!(r.stdout, b"out-from-remote");
        assert_eq!(r.stderr, b"tool pkg/in.txt|A=1,B=2|wd");
        // The input was uploaded.
        assert!(server
            .get_blob(&DigestFn::Sha256.digest(b"input"))
            .is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cached_success_is_not_re_executed_but_failures_are() {
        let server = FakeReapiServer::new();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = calls.clone();
        server.set_executor(move |ctx| {
            let n = c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let res = ActionResult {
                exit_code: if n == 0 { 1 } else { 0 },
                stdout_raw: b"x".to_vec(),
                ..Default::default()
            };
            // Like a real server, only successful results are cached.
            if res.exit_code == 0 {
                ctx.server.put_action_result(ctx.action_digest, res.clone());
            }
            Ok(res)
        });
        let ex = executor(&server, true);
        let run = || {
            ex.execute(
                &["t".into()],
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                "",
                Duration::from_secs(1),
            )
            .unwrap()
        };
        assert_eq!(run().exit_code, 1);
        assert_eq!(run().exit_code, 0);
        assert_eq!(run().exit_code, 0); // the cached success is reused
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
