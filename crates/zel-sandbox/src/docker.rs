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
use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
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
    /// The wrapped command line: `docker run` under the `process-wrapper`.
    pub fn build(&self) -> Vec<String> {
        ProcessWrapperCommandLine {
            wrapper: self.process_wrapper.clone(),
            args: self.docker_command(),
            timeout: self.timeout,
            ..Default::default()
        }
        .build()
    }

    /// The `docker run` command line itself (without the process wrapper).
    pub fn docker_command(&self) -> Vec<String> {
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
        let base_name = self
            .sandbox_exec_root
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default();
        let inside = exec_root_inside_docker(base_name);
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
        docker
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

/// Execution info prefix under which a spawn carries its platform's execution properties.
const EXEC_PROPERTY_PREFIX: &str = "exec-property:";

/// The `--experimental_docker_*` options and the `docker` client.
#[derive(Debug, Clone, Default)]
pub struct DockerOptions {
    /// Path to the `docker` executable.
    pub client: PathBuf,
    /// `--experimental_docker_image`.
    pub default_image: String,
    /// `--experimental_docker_privileged`.
    pub privileged: bool,
    /// `--experimental_docker_use_customized_images` (default true).
    pub use_customized_images: bool,
    /// `--experimental_docker_verbose`.
    pub verbose: bool,
    /// `--remote_default_exec_properties`, used when the spawn's platform has no properties.
    pub default_exec_properties: BTreeMap<String, String>,
}

/// `DockerSandboxedSpawnRunner.dockerContainerFromSpawn`: the image of the spawn's platform,
/// when it names one with the `docker://` prefix.
pub fn docker_container_from_spawn(
    execution_info: &BTreeMap<String, String>,
    default_exec_properties: &BTreeMap<String, String>,
) -> Option<String> {
    let from_spawn: BTreeMap<&str, &str> = execution_info
        .iter()
        .filter_map(|(k, v)| Some((k.strip_prefix(EXEC_PROPERTY_PREFIX)?, v.as_str())))
        .collect();
    let value = if from_spawn.is_empty() {
        default_exec_properties
            .get(CONTAINER_IMAGE_ENTRY_NAME)
            .map(String::as_str)
    } else {
        from_spawn.get(CONTAINER_IMAGE_ENTRY_NAME).copied()
    }?;
    value.strip_prefix(DOCKER_IMAGE_PREFIX).map(str::to_string)
}

#[cfg(unix)]
extern "C" {
    fn getuid() -> u32;
    fn getgid() -> u32;
}

/// The (uid, gid) Docker runs the action as: the current user on Linux, `(0, 0)` elsewhere, where
/// Docker does not map users from the host.
pub fn current_uid_gid() -> (u32, u32) {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: getuid/getgid have no preconditions.
        unsafe { (getuid(), getgid()) }
    }
    #[cfg(not(target_os = "linux"))]
    {
        (0, 0)
    }
}

/// `DockerSandboxedSpawnRunner.isSupported`: whether `docker info` succeeds.
pub fn is_supported(
    docker: &Path,
    client_env: &BTreeMap<String, String>,
    cwd: &Path,
    verbose: bool,
) -> bool {
    let out = Command::new(docker)
        .arg("info")
        .env_clear()
        .envs(client_env)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match out {
        Ok(s) if s.success() => {
            if verbose {
                eprintln!("INFO: Docker sandboxing is supported");
            }
            true
        }
        other => {
            if verbose {
                eprintln!(
                    "ERROR: Docker sandboxing is disabled, because running 'docker info' failed: {other:?}"
                );
            }
            false
        }
    }
}

/// One slot per base image, so that building one image does not block spawns of others.
type ImageSlot = std::sync::Arc<Mutex<Option<String>>>;

fn image_slot(base_image: &str) -> ImageSlot {
    static M: OnceLock<Mutex<HashMap<String, ImageSlot>>> = OnceLock::new();
    M.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(base_image.to_string())
        .or_default()
        .clone()
}

/// Runs a Docker client command with `stdin`, returning its trimmed stdout.
fn run_docker(
    argv: &[String],
    stdin: &[u8],
    client_env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<String, String> {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .env_clear()
        .envs(client_env)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Running command {} failed: {e}", argv.join(" ")))?;
    if let Some(mut s) = child.stdin.take() {
        let _ = s.write_all(stdin);
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("Running command {} failed: {e}", argv.join(" ")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(format!(
            "Running command {} failed: {}",
            argv.join(" "),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

/// `getOrCreateCustomizedImage`: the base image with the host user added, built once per base
/// image. Only needed when running as a non-root user on Linux.
pub fn get_or_create_customized_image(
    options: &DockerOptions,
    base_image: &str,
    workspace_name: &str,
    uid: u32,
    gid: u32,
    client_env: &BTreeMap<String, String>,
    exec_root: &Path,
) -> Result<String, String> {
    if !options.use_customized_images || (uid == 0 && gid == 0) || !cfg!(target_os = "linux") {
        return Ok(base_image.to_string());
    }
    let slot = image_slot(base_image);
    let mut built = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(i) = built.as_ref() {
        return Ok(i.clone());
    }
    eprintln!("INFO: Preparing Docker image {base_image} for use...");
    let argv = customized_image_build_command(
        &options.client.to_string_lossy(),
        base_image,
        workspace_name,
        uid.into(),
        gid.into(),
    );
    let id = run_docker(
        &argv,
        customized_image_dockerfile().as_bytes(),
        client_env,
        exec_root,
    )?;
    *built = Some(id.clone());
    Ok(id)
}

/// `cleanup`: removes containers that may be stuck in the "Created" state.
pub fn remove_containers(
    docker: &Path,
    uuids: &[String],
    client_env: &BTreeMap<String, String>,
    cwd: &Path,
) {
    if uuids.is_empty() {
        return;
    }
    let Some(argv) = cleanup_command(&docker.to_string_lossy(), uuids) else {
        return;
    };
    // Containers that already exited are expected to fail the removal.
    let _ = Command::new(&argv[0])
        .args(&argv[1..])
        .env_clear()
        .envs(client_env)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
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

    #[test]
    fn image_comes_from_the_spawns_platform_or_the_defaults() {
        let defaults = BTreeMap::from([(
            "container-image".to_string(),
            "docker://default:1".to_string(),
        )]);
        let spawn = |v: &str| {
            BTreeMap::from([("exec-property:container-image".to_string(), v.to_string())])
        };
        assert_eq!(
            docker_container_from_spawn(&spawn("docker://img:2"), &defaults).as_deref(),
            Some("img:2")
        );
        assert_eq!(
            docker_container_from_spawn(&spawn("img:2"), &defaults),
            None
        );
        assert_eq!(
            docker_container_from_spawn(&BTreeMap::new(), &defaults).as_deref(),
            Some("default:1")
        );
        assert_eq!(
            docker_container_from_spawn(&BTreeMap::new(), &BTreeMap::new()),
            None
        );
    }

    #[test]
    fn customization_is_skipped_for_root_or_when_disabled() {
        let opts = DockerOptions {
            client: "docker".into(),
            use_customized_images: true,
            ..Default::default()
        };
        let env = BTreeMap::new();
        let cwd = Path::new(".");
        assert_eq!(
            get_or_create_customized_image(&opts, "img", "_main", 0, 0, &env, cwd).unwrap(),
            "img"
        );
        let off = DockerOptions {
            use_customized_images: false,
            ..opts
        };
        assert_eq!(
            get_or_create_customized_image(&off, "img", "_main", 1000, 100, &env, cwd).unwrap(),
            "img"
        );
    }
}
