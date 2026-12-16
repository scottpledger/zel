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

//! Bazel Output Service gRPC client. Shares the authenticated transport with REAPI.

use crate::grpc::{CallOptions, Channel, GrpcStatus, RetryPolicy};
use crate::options::RemoteOptions;
use crate::reapi_client::RemoteError;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use zel_proto::output_service::*;
use zel_proto::reapi::Digest;
use zel_proto::reapi::{code, Message};

const SERVICE: &str = "/bazel_output_service.BazelOutputService/";

pub struct BazelOutputService {
    channel: Arc<Channel>,
    retry: RetryPolicy,
    timeout: Duration,
}

impl BazelOutputService {
    pub fn new(channel: Arc<Channel>, retry: RetryPolicy, timeout: Duration) -> Self {
        Self {
            channel,
            retry,
            timeout,
        }
    }

    fn call<M: Message, R: Message>(&self, method: &str, request: &M) -> Result<R, RemoteError> {
        let options = CallOptions {
            timeout: Some(self.timeout),
            ..Default::default()
        };
        let bytes = request.encode_to_vec();
        let result = self.retry.run(|| {
            self.channel
                .unary(&format!("{SERVICE}{method}"), &bytes, &options)
        })?;
        Ok(R::decode(&result)?)
    }

    pub fn start_build(
        &self,
        request: &StartBuildRequest,
    ) -> Result<StartBuildResponse, RemoteError> {
        self.call("StartBuild", request)
    }

    pub fn finalize_build(&self, request: &FinalizeBuildRequest) -> Result<(), RemoteError> {
        let _: FinalizeBuildResponse = self.call("FinalizeBuild", request)?;
        Ok(())
    }

    pub fn batch_stat(&self, request: &BatchStatRequest) -> Result<BatchStatResponse, RemoteError> {
        let response: BatchStatResponse = self.call("BatchStat", request)?;
        if response.responses.len() != request.paths.len() {
            return Err(
                GrpcStatus::new(code::DATA_LOSS, "BatchStat response count mismatch").into(),
            );
        }
        Ok(response)
    }

    pub fn stage_artifacts(&self, request: &StageArtifactsRequest) -> Result<(), RemoteError> {
        let response: StageArtifactsResponse = self.call("StageArtifacts", request)?;
        if response.responses.len() != request.artifacts.len() {
            return Err(
                GrpcStatus::new(code::DATA_LOSS, "StageArtifacts response count mismatch").into(),
            );
        }
        for item in response.responses {
            if let Some(status) = item.status {
                if status.code != code::OK {
                    return Err(GrpcStatus::new(status.code, status.message).into());
                }
            }
        }
        Ok(())
    }

    pub fn finalize_artifacts(
        &self,
        request: &FinalizeArtifactsRequest,
    ) -> Result<(), RemoteError> {
        let _: FinalizeArtifactsResponse = self.call("FinalizeArtifacts", request)?;
        Ok(())
    }

    pub fn clean(&self, request: &CleanRequest) -> Result<(), RemoteError> {
        let _: CleanResponse = self.call("Clean", request)?;
        Ok(())
    }

    pub fn close(&self) {
        self.channel.close();
    }
}

/// Directory under the execroot that the output service owns.
pub const OUTPUT_TREE_LINK: &str = "bazel-out";
const STAGE_BATCH: usize = 1000;

/// One build's lifecycle against a Bazel Output Service: `StartBuild` mounts the output tree,
/// staged artifacts are finalized after the build, and `FinalizeBuild` closes the session.
pub struct OutputServiceSession {
    service: BazelOutputService,
    build_id: String,
    output_path: PathBuf,
    finalized: AtomicBool,
}

impl OutputServiceSession {
    /// Calls `StartBuild` and returns the session plus the output-path prefixes (relative to the
    /// output path) whose contents changed since the previous build.
    pub fn start(
        service: BazelOutputService,
        opts: &RemoteOptions,
        build_id: &str,
        output_base_id: &str,
    ) -> Result<(Self, Vec<String>), RemoteError> {
        if opts.remote_output_service_output_path_prefix.is_empty() {
            return Err(RemoteError::Other(
                "--experimental_remote_output_service requires \
                 --experimental_remote_output_service_output_path_prefix"
                    .into(),
            ));
        }
        let response = service.start_build(&StartBuildRequest {
            version: 1,
            output_base_id: output_base_id.into(),
            build_id: build_id.into(),
            args: Some(pack(
                "StartBuildArgs",
                &StartBuildArgs {
                    remote_cache: opts.remote_cache.clone().unwrap_or_default(),
                    instance_name: opts.remote_instance_name.clone(),
                    digest_function: opts.digest_fn.proto_value(),
                },
            )),
            output_path_prefix: opts.remote_output_service_output_path_prefix.clone(),
            output_path_aliases: Vec::new(),
        })?;
        let suffix = response.output_path_suffix.trim_matches('/');
        let mut output_path = PathBuf::from(&opts.remote_output_service_output_path_prefix);
        if !suffix.is_empty() {
            output_path.push(suffix);
        }
        let modified = response
            .initial_output_path_contents
            .map(|c| c.modified_path_prefixes)
            .unwrap_or_default();
        Ok((
            Self {
                service,
                build_id: build_id.into(),
                output_path,
                finalized: AtomicBool::new(false),
            },
            modified,
        ))
    }

    /// The directory the output service serves (`prefix` + `output_path_suffix`).
    pub fn output_path(&self) -> &Path {
        &self.output_path
    }

    /// Stages then finalizes `files` (output-path-relative path, digest), then finalizes the
    /// build. Idempotent: only the first call talks to the service.
    pub fn finalize(
        &self,
        files: &[(String, Digest)],
        build_successful: bool,
    ) -> Result<(), RemoteError> {
        if self.finalized.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let mut result = Ok(());
        if build_successful {
            for chunk in files.chunks(STAGE_BATCH) {
                let artifacts: Vec<Artifact> = chunk
                    .iter()
                    .map(|(path, digest)| Artifact {
                        path: path.clone(),
                        locator: Some(pack(
                            "FileArtifactLocator",
                            &FileArtifactLocator {
                                digest: Some(digest.clone()),
                            },
                        )),
                    })
                    .collect();
                result = self
                    .service
                    .stage_artifacts(&StageArtifactsRequest {
                        build_id: self.build_id.clone(),
                        artifacts: artifacts.clone(),
                    })
                    .and_then(|_| {
                        self.service.finalize_artifacts(&FinalizeArtifactsRequest {
                            build_id: self.build_id.clone(),
                            artifacts,
                        })
                    });
                if result.is_err() {
                    break;
                }
            }
        }
        // Always tell the service the build ended, even when staging failed.
        let ended = self.service.finalize_build(&FinalizeBuildRequest {
            build_id: self.build_id.clone(),
            build_successful: build_successful && result.is_ok(),
        });
        self.service.close();
        result.and(ended)
    }
}

/// Points `<execroot>/bazel-out` at the output service's directory.
pub fn mount_output_tree(execroot: &Path, output_path: &Path) -> Result<(), String> {
    let fail = |what: &str, e: std::io::Error| format!("{what}: {e}");
    std::fs::create_dir_all(output_path)
        .map_err(|e| fail(&format!("Failed to create {}", output_path.display()), e))?;
    let link = execroot.join(OUTPUT_TREE_LINK);
    match std::fs::symlink_metadata(&link) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if std::fs::read_link(&link).ok().as_deref() == Some(output_path) {
                return Ok(());
            }
            std::fs::remove_file(&link)
                .or_else(|_| std::fs::remove_dir(&link))
                .map_err(|e| fail(&format!("Failed to replace {}", link.display()), e))?;
        }
        Ok(_) => {
            // A real directory: only replace it when there is nothing to lose.
            std::fs::remove_dir(&link).map_err(|_| {
                format!(
                    "{} is a non-empty local output tree; run `clean` before using \
                     --experimental_remote_output_service",
                    link.display()
                )
            })?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(fail(&format!("Failed to stat {}", link.display()), e)),
    }
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(output_path, &link);
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_dir(output_path, &link);
    linked.map_err(|e| fail(&format!("Failed to link {}", link.display()), e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_server::FakeReapiServer;
    use zel_proto::reapi::{Digest, RpcStatus};

    #[test]
    fn authenticated_transport_all_six_methods_and_errors() {
        let server = FakeReapiServer::new();
        server.configure(|cfg| {
            for method in ["StartBuild", "FinalizeBuild", "FinalizeArtifacts", "Clean"] {
                cfg.unary_responses
                    .insert(format!("{SERVICE}{method}"), Vec::new());
            }
            cfg.unary_responses.insert(
                format!("{SERVICE}BatchStat"),
                BatchStatResponse {
                    responses: vec![StatResponse { stat: None }],
                }
                .encode_to_vec(),
            );
            cfg.unary_responses.insert(
                format!("{SERVICE}StageArtifacts"),
                StageArtifactsResponse {
                    responses: vec![StageArtifactResponse {
                        status: Some(RpcStatus::default()),
                    }],
                }
                .encode_to_vec(),
            );
        });
        let channel = Arc::new(Channel::new(
            server.connector(),
            1,
            vec![("authorization".into(), "******".into())],
        ));
        let client =
            BazelOutputService::new(channel, RetryPolicy::default(), Duration::from_secs(5));
        let artifact = Artifact {
            path: "bin/a".into(),
            locator: Some(pack(
                "FileArtifactLocator",
                &FileArtifactLocator {
                    digest: Some(Digest {
                        hash: "abc".into(),
                        size_bytes: 3,
                    }),
                },
            )),
        };
        client
            .start_build(&StartBuildRequest {
                version: 1,
                build_id: "b".into(),
                ..Default::default()
            })
            .unwrap();
        client
            .batch_stat(&BatchStatRequest {
                build_id: "b".into(),
                paths: vec!["bin/a".into()],
            })
            .unwrap();
        client
            .stage_artifacts(&StageArtifactsRequest {
                build_id: "b".into(),
                artifacts: vec![artifact.clone()],
            })
            .unwrap();
        client
            .finalize_artifacts(&FinalizeArtifactsRequest {
                build_id: "b".into(),
                artifacts: vec![artifact.clone()],
            })
            .unwrap();
        client
            .finalize_build(&FinalizeBuildRequest {
                build_id: "b".into(),
                build_successful: false,
            })
            .unwrap();
        client
            .clean(&CleanRequest {
                output_base_id: "workspace".into(),
            })
            .unwrap();
        for method in [
            "StartBuild",
            "FinalizeBuild",
            "BatchStat",
            "StageArtifacts",
            "FinalizeArtifacts",
            "Clean",
        ] {
            assert_eq!(server.request_count(method), 1);
            assert!(server
                .last_headers(method)
                .unwrap()
                .iter()
                .any(|(key, value)| key == "authorization" && value == "******"));
        }
        server.configure(|cfg| {
            cfg.unary_responses.insert(
                format!("{SERVICE}StageArtifacts"),
                StageArtifactsResponse {
                    responses: vec![StageArtifactResponse {
                        status: Some(RpcStatus {
                            code: code::NOT_FOUND,
                            message: "missing CAS artifact".into(),
                            ..Default::default()
                        }),
                    }],
                }
                .encode_to_vec(),
            );
        });
        assert!(matches!(
            client.stage_artifacts(&StageArtifactsRequest {
                build_id: "b".into(),
                artifacts: vec![artifact]
            }),
            Err(RemoteError::NotFound)
        ));
        assert!(
            matches!(client.batch_stat(&BatchStatRequest { build_id: "b".into(), paths: Vec::new() }), Err(RemoteError::Grpc(e)) if e.code == code::DATA_LOSS)
        );
        client.close();
    }

    fn session_fixture(server: &FakeReapiServer) -> (BazelOutputService, RemoteOptions) {
        server.configure(|cfg| {
            cfg.unary_responses.insert(
                format!("{SERVICE}StartBuild"),
                StartBuildResponse {
                    initial_output_path_contents: Some(InitialOutputPathContents {
                        build_id: "b".into(),
                        modified_path_prefixes: vec!["k8-fastbuild/bin".into()],
                    }),
                    output_path_suffix: "suffix".into(),
                }
                .encode_to_vec(),
            );
            for method in ["FinalizeBuild", "FinalizeArtifacts"] {
                cfg.unary_responses
                    .insert(format!("{SERVICE}{method}"), Vec::new());
            }
            cfg.unary_responses.insert(
                format!("{SERVICE}StageArtifacts"),
                StageArtifactsResponse {
                    responses: vec![StageArtifactResponse { status: None }],
                }
                .encode_to_vec(),
            );
        });
        let channel = Arc::new(Channel::new(server.connector(), 1, Vec::new()));
        let service =
            BazelOutputService::new(channel, RetryPolicy::default(), Duration::from_secs(5));
        let opts = RemoteOptions {
            remote_output_service_output_path_prefix: "/tmp/prefix".into(),
            ..Default::default()
        };
        (service, opts)
    }

    #[test]
    fn session_lifecycle_stages_files_then_finalizes_once() {
        let server = FakeReapiServer::new();
        let (service, opts) = session_fixture(&server);
        let (session, modified) = OutputServiceSession::start(service, &opts, "b", "base").unwrap();
        assert_eq!(modified, vec!["k8-fastbuild/bin".to_string()]);
        assert_eq!(session.output_path(), Path::new("/tmp/prefix/suffix"));
        let digest = Digest {
            hash: "abc".into(),
            size_bytes: 3,
        };
        session
            .finalize(&[("k8-fastbuild/bin/a".into(), digest)], true)
            .unwrap();
        session.finalize(&[], true).unwrap();
        for method in [
            "StartBuild",
            "StageArtifacts",
            "FinalizeArtifacts",
            "FinalizeBuild",
        ] {
            assert_eq!(server.request_count(method), 1, "{method}");
        }
    }

    #[test]
    fn failed_build_skips_staging_but_finalizes_build() {
        let server = FakeReapiServer::new();
        let (service, opts) = session_fixture(&server);
        let (session, _) = OutputServiceSession::start(service, &opts, "b", "base").unwrap();
        let digest = Digest {
            hash: "abc".into(),
            size_bytes: 3,
        };
        session.finalize(&[("a".into(), digest)], false).unwrap();
        assert_eq!(server.request_count("StageArtifacts"), 0);
        assert_eq!(server.request_count("FinalizeBuild"), 1);
    }

    #[test]
    fn start_requires_output_path_prefix() {
        let server = FakeReapiServer::new();
        let (service, _) = session_fixture(&server);
        assert!(OutputServiceSession::start(service, &RemoteOptions::default(), "b", "x").is_err());
    }

    #[test]
    fn mount_replaces_symlink_and_empty_dir_but_not_populated_dir() {
        let dir = std::env::temp_dir().join(format!("zel-mount-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let execroot = dir.join("execroot");
        std::fs::create_dir_all(execroot.join(OUTPUT_TREE_LINK)).unwrap();
        let target = dir.join("served");
        mount_output_tree(&execroot, &target).unwrap();
        assert_eq!(
            std::fs::read_link(execroot.join(OUTPUT_TREE_LINK)).unwrap(),
            target
        );
        let other = dir.join("served2");
        mount_output_tree(&execroot, &other).unwrap();
        assert_eq!(
            std::fs::read_link(execroot.join(OUTPUT_TREE_LINK)).unwrap(),
            other
        );
        // Directory symlinks are removed with `remove_dir` on Windows.
        let link = execroot.join(OUTPUT_TREE_LINK);
        std::fs::remove_file(&link)
            .or_else(|_| std::fs::remove_dir(&link))
            .unwrap();
        std::fs::create_dir_all(execroot.join(OUTPUT_TREE_LINK)).unwrap();
        std::fs::write(execroot.join(OUTPUT_TREE_LINK).join("f"), b"x").unwrap();
        assert!(mount_output_tree(&execroot, &target).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
