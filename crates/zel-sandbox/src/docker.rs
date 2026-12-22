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

//! Docker sandbox command-line generation. Mirrors `DockerCommandLineBuilder.java` and the
//! pure helpers of `DockerSandboxedSpawnRunner.java`.

use crate::process_wrapper::CommandLineBuilder as ProcessWrapperCommandLine;
use std::collections::BTreeMap;
use std::time::Duration;

/// `DockerSandboxedSpawnRunner.CONTAINER_IMAGE_ENTRY_NAME`.
pub const CONTAINER_IMAGE_ENTRY_NAME: &str = "container-image";
/// `DockerSandboxedSpawnRunner.DOCKER_IMAGE_PREFIX`.
pub const DOCKER_IMAGE_PREFIX: &str = "docker://";
/// `DockerSandboxedSpawnRunner.EXECROOT_PREFIX`.
pub const EXECROOT_PREFIX: &str = "/execroot";

/// The execroot path inside the container for a sandbox exec root whose base name is `base_name`.
pub fn exec_root_inside_docker(base_name: &str) -> String {
    format!("{EXECROOT_PREFIX}/{base_name}")
}

/// `DockerSandboxedSpawnRunner.dockerContainerFromSpawn`: the image named by the single
/// `container-image` platform property whose value starts with `docker://`. Properties with other
/// names or without the prefix are ignored; more than one match is an error.
pub fn container_image_from_properties(
    properties: &[(String, String)],
    platform_label: &str,
) -> Result<Option<String>, String> {
    let mut images = properties
        .iter()
        .filter(|(name, _)| name == CONTAINER_IMAGE_ENTRY_NAME)
        .filter_map(|(_, value)| value.strip_prefix(DOCKER_IMAGE_PREFIX));
    let first = images.next();
    if images.next().is_some() {
        return Err(format!(
            "Platform {platform_label} contained multiple container-image entries, but only one is allowed."
        ));
    }
    Ok(first.map(str::to_string))
}

/// `DockerCommandLineBuilder`: the `docker run` command, wrapped by `process-wrapper`.
#[derive(Debug, Clone, Default)]
pub struct DockerCommandLineBuilder {
    pub process_wrapper: String,
    pub docker_client: String,
    pub image_name: String,
    pub command_arguments: Vec<String>,
    /// Host path of the sandbox exec root.
    pub sandbox_exec_root: String,
    pub environment_variables: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
    pub create_network_namespace: bool,
    pub uuid: Option<String>,
    pub uid: u64,
    pub gid: u64,
    pub command_id: String,
    pub privileged: bool,
    /// `(source, target)` bind mounts (`--sandbox_add_mount_pair`).
    pub additional_mounts: Vec<(String, String)>,
}

impl DockerCommandLineBuilder {
    pub fn build(&self) -> Vec<String> {
        assert!(
            !self.sandbox_exec_root.is_empty(),
            "sandboxExecRoot must be set"
        );
        assert!(!self.image_name.is_empty(), "imageName must be set");
        assert!(
            !self.command_arguments.is_empty(),
            "commandArguments must be set"
        );
        let mut docker = vec![
            self.docker_client.clone(),
            "run".to_string(),
            "--rm".to_string(),
            if self.create_network_namespace {
                "--network=none"
            } else {
                "--network=host"
            }
            .to_string(),
        ];
        if self.privileged {
            docker.push("--privileged".to_string());
        }
        for (k, v) in &self.environment_variables {
            docker.push("-e".to_string());
            docker.push(format!("{k}={v}"));
        }
        // `Path` splits on both separators on Windows.
        let base_name = std::path::Path::new(&self.sandbox_exec_root)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let inside = exec_root_inside_docker(&base_name);
        docker.push("-v".to_string());
        docker.push(format!("{}:{inside}", self.sandbox_exec_root));
        docker.push("-w".to_string());
        docker.push(inside);
        for (source, target) in &self.additional_mounts {
            docker.push("-v".to_string());
            docker.push(format!("{source}:{target}"));
        }
        let mut uid_gid = String::new();
        if self.uid != 0 {
            uid_gid.push_str(&self.uid.to_string());
        }
        if self.gid != 0 {
            uid_gid.push(':');
            uid_gid.push_str(&self.gid.to_string());
        }
        if !uid_gid.is_empty() {
            docker.push("-u".to_string());
            docker.push(uid_gid);
        }
        if !self.command_id.is_empty() {
            docker.push("-l".to_string());
            docker.push(format!("command_id={}", self.command_id));
        }
        if let Some(uuid) = &self.uuid {
            docker.push("--name".to_string());
            docker.push(uuid.clone());
        }
        docker.push(self.image_name.clone());
        docker.extend(self.command_arguments.iter().cloned());
        if self.process_wrapper.is_empty() {
            // No external process-wrapper: the caller enforces the timeout itself.
            return docker;
        }
        ProcessWrapperCommandLine {
            wrapper: self.process_wrapper.clone(),
            args: docker,
            timeout: self.timeout,
            ..Default::default()
        }
        .build()
    }
}

/// The Dockerfile `DockerSandboxedSpawnRunner.getOrCreateCustomizedImage` pipes to `docker build`.
pub fn customized_image_dockerfile() -> String {
    concat!(
        "ARG image\n",
        "FROM $image\n",
        "ARG work_dir\n",
        "RUN mkdir --parents $work_dir\n",
        "ARG group_name\n",
        "ARG gid\n",
        "RUN groupadd --non-unique --gid $gid $group_name\n",
        "ARG user_name\n",
        "ARG uid\n",
        "RUN useradd --non-unique --no-log-init --create-home --gid $gid --home-dir $work_dir --no-user-group --uid $uid $user_name\n",
        "RUN chown --recursive $uid:$gid $work_dir\n",
        "USER $user_name:$group_name\n",
        "ENV HOME $work_dir\n",
        "ENV USER $user_name\n",
        "WORKDIR $work_dir\n",
    )
    .to_string()
}

/// The `docker build` command that creates the customized image (the Dockerfile is read from stdin).
pub fn customized_image_build_command(
    docker_client: &str,
    image: &str,
    exec_root_base_name: &str,
    uid: u64,
    gid: u64,
) -> Vec<String> {
    let mut cmd = vec![docker_client.to_string(), "build".to_string()];
    for arg in [
        format!("image={image}"),
        format!("work_dir={}", exec_root_inside_docker(exec_root_base_name)),
        "group_name=bazelbuild".to_string(),
        format!("gid={gid}"),
        "user_name=bazelbuild".to_string(),
        format!("uid={uid}"),
    ] {
        cmd.push("--build-arg".to_string());
        cmd.push(arg);
    }
    cmd.push("-q".to_string());
    cmd.push("-".to_string());
    cmd
}

/// `DockerSandboxedSpawnRunner.cleanup`'s `docker rm -fv <uuids>`; `None` when nothing is left.
pub fn cleanup_command(docker_client: &str, uuids: &[String]) -> Option<Vec<String>> {
    if uuids.is_empty() {
        return None;
    }
    let mut cmd = vec![
        docker_client.to_string(),
        "rm".to_string(),
        "-fv".to_string(),
    ];
    cmd.extend(uuids.iter().cloned());
    Some(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builder() -> DockerCommandLineBuilder {
        DockerCommandLineBuilder {
            process_wrapper: "/pw".into(),
            docker_client: "/usr/bin/docker".into(),
            image_name: "ubuntu:22.04".into(),
            command_arguments: vec!["/bin/echo".into(), "hi".into()],
            sandbox_exec_root: "/sb/docker/3/execroot/ws".into(),
            ..Default::default()
        }
    }

    #[test]
    fn minimal_run_command() {
        assert_eq!(
            builder().build(),
            [
                "/pw",
                "/usr/bin/docker",
                "run",
                "--rm",
                "--network=host",
                "-v",
                "/sb/docker/3/execroot/ws:/execroot/ws",
                "-w",
                "/execroot/ws",
                "ubuntu:22.04",
                "/bin/echo",
                "hi",
            ]
        );
    }

    #[test]
    fn full_run_command() {
        let mut b = builder();
        b.create_network_namespace = true;
        b.privileged = true;
        b.environment_variables = BTreeMap::from([("A".into(), "1".into())]);
        b.additional_mounts = vec![("/src".into(), "/dst".into())];
        b.uid = 1000;
        b.gid = 100;
        b.command_id = "cid".into();
        b.uuid = Some("u-1".into());
        b.timeout = Some(Duration::from_secs(30));
        assert_eq!(
            b.build(),
            [
                "/pw",
                "--timeout=30",
                "/usr/bin/docker",
                "run",
                "--rm",
                "--network=none",
                "--privileged",
                "-e",
                "A=1",
                "-v",
                "/sb/docker/3/execroot/ws:/execroot/ws",
                "-w",
                "/execroot/ws",
                "-v",
                "/src:/dst",
                "-u",
                "1000:100",
                "-l",
                "command_id=cid",
                "--name",
                "u-1",
                "ubuntu:22.04",
                "/bin/echo",
                "hi",
            ]
        );
    }

    #[test]
    fn uid_gid_flag_quirks_match_bazel() {
        let mut b = builder();
        b.uid = 7;
        assert!(b.build().windows(2).any(|w| w == ["-u", "7"]));
        // A non-zero gid without a uid yields ":gid", exactly like the Java builder.
        b.uid = 0;
        b.gid = 9;
        assert!(b.build().windows(2).any(|w| w == ["-u", ":9"]));
    }

    #[test]
    fn container_image_property_parsing() {
        let p = |n: &str, v: &str| (n.to_string(), v.to_string());
        assert_eq!(container_image_from_properties(&[], "//p:plat"), Ok(None));
        assert_eq!(
            container_image_from_properties(
                &[
                    p("OSFamily", "linux"),
                    p("container-image", "docker://img:1")
                ],
                "//p:plat"
            ),
            Ok(Some("img:1".into()))
        );
        // Not a docker:// reference: ignored.
        assert_eq!(
            container_image_from_properties(&[p("container-image", "gcr.io/x")], "//p:plat"),
            Ok(None)
        );
        assert_eq!(
            container_image_from_properties(
                &[p("container-image", "docker://a"), p("container-image", "docker://b")],
                "//p:plat"
            ),
            Err("Platform //p:plat contained multiple container-image entries, but only one is allowed.".into())
        );
    }

    #[test]
    fn customized_image_build_and_cleanup() {
        assert_eq!(
            customized_image_build_command("docker", "img", "ws", 1000, 100),
            [
                "docker",
                "build",
                "--build-arg",
                "image=img",
                "--build-arg",
                "work_dir=/execroot/ws",
                "--build-arg",
                "group_name=bazelbuild",
                "--build-arg",
                "gid=100",
                "--build-arg",
                "user_name=bazelbuild",
                "--build-arg",
                "uid=1000",
                "-q",
                "-",
            ]
        );
        assert!(customized_image_dockerfile().starts_with("ARG image\nFROM $image\n"));
        assert_eq!(cleanup_command("docker", &[]), None);
        assert_eq!(
            cleanup_command("docker", &["a".into(), "b".into()]),
            Some(vec![
                "docker".into(),
                "rm".into(),
                "-fv".into(),
                "a".into(),
                "b".into()
            ])
        );
    }
}
