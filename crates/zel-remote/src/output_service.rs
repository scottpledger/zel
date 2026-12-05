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
use crate::reapi_client::RemoteError;
use std::sync::Arc;
use std::time::Duration;
use zel_proto::output_service::*;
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
}
