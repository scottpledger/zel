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

//! `DockerSandboxedSpawnRunner` helpers (`--experimental_enable_docker_sandbox`): the
//! `docker run` command line (`DockerCommandLineBuilder`), image selection from the platform's
//! `container-image` property, customized images and container cleanup.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

/// The name of the container image entry in the platform's execution properties.
pub const CONTAINER_IMAGE_ENTRY_NAME: &str = "container-image";
const DOCKER_IMAGE_PREFIX: &str = "docker://";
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

/// `DockerCommandLineBuilder`.
#[derive(Debug, Clone, Default)]
pub struct DockerCommandLineBuilder {
    pub docker_client: String,
    pub image_name: String,
    pub command_arguments: Vec<String>,
    pub sandbox_exec_root: PathBuf,
    pub environment_variables: BTreeMap<String, String>,
    pub create_network_namespace: bool,
    pub uuid: Option<String>,
    /// 0 means "do not set" (root, or an OS that does not map users).
    pub uid: u32,
    pub gid: u32,
    pub command_id: String,
    pub privileged: bool,
    /// (source, target) pairs of `--sandbox_add_mount_pair`.
    pub additional_mounts: Vec<(String, String)>,
}

impl DockerCommandLineBuilder {
    /// The directory of the sandbox execroot inside the container.
    pub fn exec_root_inside_docker(&self) -> String {
        let base = self
            .sandbox_exec_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("/execroot/{base}")
    }

    /// The `docker run` command line (without the process wrapper).
    pub fn build(&self) -> Result<Vec<String>, String> {
        if self.image_name.is_empty() {
            return Err("imageName must be set".into());
        }
        if self.command_arguments.is_empty() {
            return Err("commandArguments must be set".into());
        }
        let mut c = vec![self.docker_client.clone(), "run".into(), "--rm".into()];
        c.push(if self.create_network_namespace {
            "--network=none".into()
        } else {
            "--network=host".into()
        });
        if self.privileged {
            c.push("--privileged".into());
        }
        for (k, v) in &self.environment_variables {
            c.push("-e".into());
            c.push(format!("{k}={v}"));
        }
        let inside = self.exec_root_inside_docker();
        c.push("-v".into());
        c.push(format!("{}:{inside}", self.sandbox_exec_root.display()));
        c.push("-w".into());
        c.push(inside);
        for (source, target) in &self.additional_mounts {
            c.push("-v".into());
            c.push(format!("{source}:{target}"));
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
            c.push("-u".into());
            c.push(uid_gid);
        }
        if !self.command_id.is_empty() {
            c.push("-l".into());
            c.push(format!("command_id={}", self.command_id));
        }
        if let Some(uuid) = &self.uuid {
            c.push("--name".into());
            c.push(uuid.clone());
        }
        c.push(self.image_name.clone());
        c.extend(self.command_arguments.iter().cloned());
        Ok(c)
    }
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

/// The Dockerfile that adds the host user to `image` (`getOrCreateCustomizedImage`).
pub fn customized_dockerfile() -> &'static str {
    "ARG image\n\
     FROM $image\n\
     ARG work_dir\n\
     RUN mkdir --parents $work_dir\n\
     ARG group_name\n\
     ARG gid\n\
     RUN groupadd --non-unique --gid $gid $group_name\n\
     ARG user_name\n\
     ARG uid\n\
     RUN useradd --non-unique --no-log-init --create-home --gid $gid --home-dir $work_dir --no-user-group --uid $uid $user_name\n\
     RUN chown --recursive $uid:$gid $work_dir\n\
     USER $user_name:$group_name\n\
     ENV HOME $work_dir\n\
     ENV USER $user_name\n\
     WORKDIR $work_dir\n"
}

/// The `docker build` arguments of the customized image.
pub fn customized_build_args(
    docker: &str,
    image: &str,
    workspace_name: &str,
    uid: u32,
    gid: u32,
) -> Vec<String> {
    let mut a = vec![docker.to_string(), "build".to_string()];
    for (k, v) in [
        ("image", image.to_string()),
        ("work_dir", format!("/execroot/{workspace_name}")),
        ("group_name", "bazelbuild".to_string()),
        ("gid", gid.to_string()),
        ("user_name", "bazelbuild".to_string()),
        ("uid", uid.to_string()),
    ] {
        a.push("--build-arg".into());
        a.push(format!("{k}={v}"));
    }
    a.push("-q".into());
    a.push("-".into());
    a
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
    let argv = customized_build_args(
        &options.client.to_string_lossy(),
        base_image,
        workspace_name,
        uid,
        gid,
    );
    let id = run_docker(
        &argv,
        customized_dockerfile().as_bytes(),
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
    // Containers that already exited are expected to fail the removal.
    let _ = Command::new(docker)
        .args(["rm", "-fv"])
        .args(uuids)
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
            docker_client: "/usr/bin/docker".into(),
            image_name: "ubuntu:latest".into(),
            command_arguments: vec!["/bin/echo".into(), "hi".into()],
            sandbox_exec_root: "/sb/docker/1/execroot/_main".into(),
            environment_variables: BTreeMap::from([("A".into(), "1".into())]),
            create_network_namespace: true,
            uuid: Some("uuid-1".into()),
            uid: 1000,
            gid: 100,
            command_id: "cmd".into(),
            privileged: true,
            additional_mounts: vec![("/src".into(), "/dst".into())],
        }
    }

    #[test]
    fn builds_the_docker_run_command_line() {
        assert_eq!(
            builder().build().unwrap(),
            [
                "/usr/bin/docker",
                "run",
                "--rm",
                "--network=none",
                "--privileged",
                "-e",
                "A=1",
                "-v",
                "/sb/docker/1/execroot/_main:/execroot/_main",
                "-w",
                "/execroot/_main",
                "-v",
                "/src:/dst",
                "-u",
                "1000:100",
                "-l",
                "command_id=cmd",
                "--name",
                "uuid-1",
                "ubuntu:latest",
                "/bin/echo",
                "hi"
            ]
        );
    }

    #[test]
    fn network_user_and_optional_flags() {
        let mut b = builder();
        b.create_network_namespace = false;
        b.privileged = false;
        b.uid = 0;
        b.gid = 7;
        b.command_id.clear();
        b.uuid = None;
        b.additional_mounts.clear();
        let c = b.build().unwrap();
        assert!(c.contains(&"--network=host".to_string()));
        assert!(!c.contains(&"--privileged".to_string()));
        // `if (uid != 0)` and `if (gid != 0)` are independent, as in Bazel.
        assert!(c.windows(2).any(|w| w == ["-u", ":7"]));
        assert!(!c.contains(&"-l".to_string()));
        assert!(!c.contains(&"--name".to_string()));
        b.uid = 0;
        b.gid = 0;
        assert!(!b.build().unwrap().contains(&"-u".to_string()));
        b.image_name.clear();
        assert!(b.build().is_err());
    }

    #[test]
    fn image_comes_from_the_platform_with_the_docker_prefix() {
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
        // Without the prefix the entry is ignored.
        assert_eq!(
            docker_container_from_spawn(&spawn("img:2"), &defaults),
            None
        );
        // A spawn without platform properties uses the default properties.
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
    fn customized_image_build_arguments() {
        let a = customized_build_args("docker", "ubuntu", "_main", 1000, 100);
        assert_eq!(a[..2], ["docker", "build"]);
        assert!(a.contains(&"work_dir=/execroot/_main".to_string()));
        assert!(a.contains(&"uid=1000".to_string()));
        assert!(a.contains(&"gid=100".to_string()));
        assert_eq!(a[a.len() - 2..], ["-q", "-"]);
        assert!(customized_dockerfile().contains("USER $user_name:$group_name"));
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
