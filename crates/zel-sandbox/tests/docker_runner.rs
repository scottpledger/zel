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

//! The Docker sandbox runner against a fake `docker` client that runs the command on the host
//! inside the mounted sandbox execroot.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use zel_sandbox::docker::DockerOptions;
use zel_sandbox::sandbox::{SandboxKind, SandboxOptions, SandboxRunner};
use zel_sandbox::{Spawn, SpawnStatus};
use zel_vfs::PathFragment;

const FAKE_DOCKER: &str = r#"#!/bin/sh
echo "$@" >> "$FAKE_DOCKER_LOG"
[ "$1" = run ] || exit 0
shift
mount=
while [ $# -gt 0 ]; do
  case "$1" in
    --rm|--network=*|--privileged) shift;;
    -e) export "$2"; shift 2;;
    -v) [ -z "$mount" ] && mount="$2"; shift 2;;
    -w|-u|-l|--name) shift 2;;
    *) break;;
  esac
done
shift
cd "${mount%%:*}" && exec "$@"
"#;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("zel-docker-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

fn spawn(script: &str, inputs: &[&str], outputs: &[&str]) -> Spawn {
    Spawn {
        mnemonic: "Genrule".into(),
        owner_label: "//:x".into(),
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        env: BTreeMap::from([("A".to_string(), "1".to_string())]),
        inputs: inputs.iter().map(|s| PathFragment::create(s)).collect(),
        outputs: outputs.iter().map(|s| PathFragment::create(s)).collect(),
        ..Default::default()
    }
}

struct Fixture {
    root: PathBuf,
    runner: SandboxRunner,
    log: PathBuf,
}

fn fixture(name: &str, image: &str) -> Fixture {
    let root = tmp(name);
    let er = root.join("execroot/ws");
    std::fs::create_dir_all(er.join("pkg")).unwrap();
    std::fs::write(er.join("pkg/in.txt"), "data").unwrap();
    std::fs::write(er.join("pkg/undeclared.txt"), "secret").unwrap();
    let client = root.join("docker");
    std::fs::write(&client, FAKE_DOCKER).unwrap();
    std::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o755)).unwrap();
    let log = root.join("docker.log");
    let client_env = BTreeMap::from([
        (
            "FAKE_DOCKER_LOG".to_string(),
            log.to_string_lossy().into_owned(),
        ),
        ("PATH".to_string(), "/usr/bin:/bin".to_string()),
    ]);
    let runner = SandboxRunner::new(
        SandboxKind::Docker,
        &er,
        &root.join("sandbox"),
        SandboxOptions {
            docker: Some(DockerOptions {
                client,
                default_image: image.to_string(),
                use_customized_images: false,
                ..Default::default()
            }),
            default_allow_network: false,
            ..Default::default()
        },
        client_env,
        None,
    );
    Fixture { root, runner, log }
}

#[test]
fn runs_the_action_through_docker_with_copied_inputs() {
    let f = fixture("run", "ubuntu:24.04");
    let s = spawn(
        "cat pkg/in.txt > out/o.txt; test ! -L pkg/in.txt && echo copied >> out/o.txt; test ! -e pkg/undeclared.txt && echo hidden >> out/o.txt; echo $A >> out/o.txt",
        &["pkg/in.txt"],
        &["out/o.txt"],
    );
    let res = f.runner.exec(&s).unwrap();
    assert_eq!(
        res.status,
        SpawnStatus::Success,
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert_eq!(res.runner_name, "docker");
    let out = std::fs::read_to_string(f.root.join("execroot/ws/out/o.txt")).unwrap();
    assert_eq!(out, "datacopied\nhidden\n1\n");
    let log = std::fs::read_to_string(&f.log).unwrap();
    // No network (`--nosandbox_default_allow_network`), the spawn's environment goes through -e,
    // the sandbox execroot is mounted at /execroot/<workspace>, and the image is the default.
    assert!(
        log.contains("run --rm --network=none -e A=1 -e TMPDIR=/tmp -v "),
        "{log}"
    );
    assert!(log.contains(":/execroot/ws -w /execroot/ws"), "{log}");
    assert!(log.contains(" ubuntu:24.04 /bin/sh -c "), "{log}");
}

#[test]
fn the_platform_container_image_overrides_the_default() {
    let f = fixture("platform", "default:1");
    let mut s = spawn("true", &[], &[]);
    s.execution_info.insert(
        "exec-property:container-image".into(),
        "docker://from-platform:2".into(),
    );
    let res = f.runner.exec(&s).unwrap();
    assert_eq!(res.status, SpawnStatus::Success);
    let log = std::fs::read_to_string(&f.log).unwrap();
    assert!(log.contains(" from-platform:2 /bin/sh"), "{log}");
    assert!(!log.contains("default:1"), "{log}");
}

#[test]
fn a_missing_image_is_an_execution_failure() {
    let f = fixture("noimage", "");
    let res = f.runner.exec(&spawn("true", &[], &[])).unwrap();
    assert_eq!(res.status, SpawnStatus::ExecutionFailed);
    let msg = res.failure_message.unwrap();
    assert!(
        msg.contains("no image could be found") && msg.contains("--experimental_docker_image"),
        "{msg}"
    );
    // The docker client was never started.
    assert!(!Path::new(&f.log).exists());
}

#[test]
fn tool_runfiles_are_copied_not_linked() {
    let f = fixture("runfiles", "img:1");
    let er = f.root.join("execroot/ws");
    std::fs::create_dir_all(er.join("tool.runfiles/_main")).unwrap();
    std::os::unix::fs::symlink(
        er.join("pkg/in.txt"),
        er.join("tool.runfiles/_main/data.txt"),
    )
    .unwrap();
    std::fs::write(
        er.join("tool.runfiles_manifest"),
        "_main/data.txt pkg/in.txt\n",
    )
    .unwrap();
    let mut s = spawn(
        "test ! -L tool.runfiles/_main/data.txt && test ! -L tool.runfiles_manifest && cat tool.runfiles/_main/data.txt > out/o.txt",
        &[],
        &["out/o.txt"],
    );
    s.tool_inputs = vec![PathFragment::create("tool")];
    let res = f.runner.exec(&s).unwrap();
    assert_eq!(
        res.status,
        SpawnStatus::Success,
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(er.join("out/o.txt")).unwrap(),
        "data"
    );
}

#[test]
fn a_timed_out_spawn_removes_its_container() {
    let f = fixture("timeout", "img:1");
    let mut s = spawn("sleep 30", &[], &[]);
    s.execution_info.insert("timeout".into(), "1".into());
    let res = f.runner.exec(&s).unwrap();
    assert_eq!(res.status, SpawnStatus::Timeout);
    let log = std::fs::read_to_string(&f.log).unwrap();
    assert!(log.contains("rm -fv zel-"), "{log}");
}

#[test]
fn mount_pairs_are_resolved_like_the_other_runners() {
    let mut f = fixture("mounts", "img:1");
    f.runner.options.mount_pairs = vec![
        ("/host/src".to_string(), "/in/container".to_string()),
        ("rel".to_string(), "/rel/target".to_string()),
    ];
    let res = f.runner.exec(&spawn("true", &[], &[])).unwrap();
    assert_eq!(res.status, SpawnStatus::Success);
    let log = std::fs::read_to_string(&f.log).unwrap();
    assert!(log.contains("-v /host/src:/in/container"), "{log}");
    // A relative source is resolved against the sandbox execroot.
    assert!(log.contains("/execroot/ws/rel:/rel/target"), "{log}");

    // A relative target is rejected.
    f.runner.options.mount_pairs = vec![("/a".to_string(), "rel".to_string())];
    let res = f.runner.exec(&spawn("true", &[], &[])).unwrap();
    assert_eq!(res.status, SpawnStatus::ExecutionFailed);
    assert!(res
        .failure_message
        .unwrap()
        .contains("must be an absolute path"));
}

#[test]
fn symlink_inputs_below_the_exec_root_stay_valid_inside_the_sandbox() {
    let f = fixture("symlinks", "img:1");
    let er = f.root.join("execroot/ws");
    std::os::unix::fs::symlink(er.join("pkg/in.txt"), er.join("pkg/link.txt")).unwrap();
    let mut s = spawn(
        "test -L pkg/link.txt && cat pkg/link.txt > out/o.txt",
        &["pkg/in.txt", "pkg/link.txt"],
        &["out/o.txt"],
    );
    s.symlink_inputs = vec![PathFragment::create("pkg/link.txt")];
    let res = f.runner.exec(&s).unwrap();
    assert_eq!(
        res.status,
        SpawnStatus::Success,
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(er.join("out/o.txt")).unwrap(),
        "data"
    );
}
