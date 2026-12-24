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

//! Wire models for bazel_output_service.proto and bazel_output_service_rev2.proto.

use crate::message;
use crate::reapi::{AnyMsg, Digest, Field, Message, RpcStatus};
use crate::{wire, DecodeError};

message!(CleanRequest { 1 output_base_id: String });
message!(CleanResponse {});
message!(OutputPathAlias { 1 key: String, 2 value: String });
message!(StartBuildRequest {
    1 version: i32, 2 output_base_id: String, 3 build_id: String, 4 args: Option<AnyMsg>,
    5 output_path_prefix: String, 6 output_path_aliases: Vec<OutputPathAlias>,
});
message!(InitialOutputPathContents { 1 build_id: String, 2 modified_path_prefixes: Vec<String> });
message!(StartBuildResponse {
    1 initial_output_path_contents: Option<InitialOutputPathContents>, 2 output_path_suffix: String,
});
message!(Artifact { 1 path: String, 2 locator: Option<AnyMsg> });
message!(StageArtifactsRequest { 1 build_id: String, 2 artifacts: Vec<Artifact> });
message!(StageArtifactResponse { 1 status: Option<RpcStatus> });
message!(StageArtifactsResponse { 1 responses: Vec<StageArtifactResponse> });
message!(FinalizeArtifactsRequest { 1 build_id: String, 2 artifacts: Vec<Artifact> });
message!(FinalizeArtifactsResponse {});
message!(FinalizeBuildRequest { 1 build_id: String, 2 build_successful: bool });
message!(FinalizeBuildResponse {});
message!(BatchStatRequest { 1 build_id: String, 2 paths: Vec<String> });
message!(StatFile { 1 locator: Option<AnyMsg> });
message!(StatSymlink { 1 target: String });
message!(StatDirectory {});

#[derive(Debug, Clone, PartialEq)]
pub enum StatType {
    File(StatFile),
    Symlink(StatSymlink),
    Directory(StatDirectory),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stat {
    pub kind: Option<StatType>,
}

impl Message for Stat {
    fn encode(&self, buf: &mut Vec<u8>) {
        match &self.kind {
            Some(StatType::File(f)) => Some(f.clone()).encode_field(1, buf),
            Some(StatType::Symlink(s)) => Some(s.clone()).encode_field(2, buf),
            Some(StatType::Directory(d)) => Some(d.clone()).encode_field(3, buf),
            None => {}
        }
    }

    fn merge_field(
        &mut self,
        num: u32,
        wt: u32,
        buf: &[u8],
        pos: &mut usize,
    ) -> Result<(), DecodeError> {
        if !(1..=3).contains(&num) {
            return wire::skip_field(wt, buf, pos);
        }
        if wt != wire::WIRE_TYPE_LENGTH_DELIMITED {
            return Err(DecodeError("invalid Stat oneof wire type".into()));
        }
        let data = wire::decode_bytes(buf, pos)?;
        self.kind = Some(match num {
            1 => StatType::File(StatFile::decode(data)?),
            2 => StatType::Symlink(StatSymlink::decode(data)?),
            _ => StatType::Directory(StatDirectory::decode(data)?),
        });
        Ok(())
    }
}

message!(StatResponse { 1 stat: Option<Stat> });
message!(BatchStatResponse { 1 responses: Vec<StatResponse> });
message!(StartBuildArgs { 1 remote_cache: String, 2 instance_name: String, 3 digest_function: i32 });
message!(FileArtifactLocator { 1 digest: Option<Digest> });
message!(TreeArtifactLocator { 1 tree_digest: Option<Digest>, 2 root_directory_digest: Option<Digest> });

pub fn pack<M: Message>(name: &str, message: &M) -> AnyMsg {
    AnyMsg {
        type_url: format!("type.googleapis.com/bazel_output_service_rev2.{name}"),
        value: message.encode_to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_oneof_presence_and_last_value_wins() {
        let stat = Stat {
            kind: Some(StatType::Directory(StatDirectory {})),
        };
        assert_eq!(stat.encode_to_vec(), [0x1a, 0]);
        assert_eq!(Stat::decode(&[0x0a, 0, 0x1a, 0]).unwrap(), stat);
        assert_eq!(Stat::decode(&[]).unwrap().kind, None);
        assert!(Stat::decode(&[0x18, 0]).is_err());
    }

    #[test]
    fn build_request_and_artifact_any_roundtrip() {
        let request = StartBuildRequest {
            version: 1,
            build_id: "build".into(),
            output_base_id: "workspace".into(),
            args: Some(pack(
                "StartBuildArgs",
                &StartBuildArgs {
                    remote_cache: "grpc://cache".into(),
                    instance_name: "instance".into(),
                    digest_function: 8,
                },
            )),
            output_path_prefix: "/outputs".into(),
            output_path_aliases: vec![OutputPathAlias {
                key: "/execroot/bazel-out".into(),
                value: String::new(),
            }],
        };
        assert_eq!(
            StartBuildRequest::decode(&request.encode_to_vec()).unwrap(),
            request
        );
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
        assert_eq!(
            Artifact::decode(&artifact.encode_to_vec()).unwrap(),
            artifact
        );
    }
}
