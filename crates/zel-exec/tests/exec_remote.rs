//! The remote strategy, the remote cache wrapped around local strategies, and dynamic execution
//! (local vs remote race) through `ExecRuntime`, against the in-process fake REAPI server.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zel_events::Reporter;
use zel_exec::resources::ResourceManager;
use zel_exec::strategy::{SpawnStrategyRegistry, StrategyAvailability, StrategyOptions};
use zel_exec::{DynamicOptions, ExecRuntime};
use zel_proto::reapi::{ActionResult, OutputFile};
use zel_remote::fake_server::FakeReapiServer;
use zel_remote::options::{options_from_args, RemoteOptions};
use zel_remote::spawn_runner::{LocalSpawnRunner, RemoteSpawnRunner};
use zel_sandbox::sandbox::{SandboxKind, SandboxOptions, SandboxRunner};
use zel_sandbox::{Spawn, SpawnStatus};
use zel_vfs::{LocalFileSystem, PathFragment};

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("zel-xr-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("ob/execroot/_main")).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

fn runtime(
    root: &Path,
    server: &FakeReapiServer,
    exec: bool,
    flags: &[&str],
    opts: StrategyOptions,
    dynamic: DynamicOptions,
) -> Arc<ExecRuntime> {
    let er = root.join("ob/execroot/_main");
    let av = StrategyAvailability {
        process_wrapper_sandbox: true,
        remote: true,
        remote_exec: exec,
        dynamic: true,
        ..Default::default()
    };
    let registry = SpawnStrategyRegistry::build(&opts, &av).unwrap();
    let sandbox = SandboxRunner::new(
        SandboxKind::ProcessWrapper,
        &er,
        &root.join("ob/sandbox"),
        SandboxOptions::default(),
        BTreeMap::new(),
        None,
    );
    let ropts = RemoteOptions::from_source(&options_from_args(flags)).unwrap();
    let remote = RemoteSpawnRunner::new(
        ropts,
        Some(Arc::new(server.client(exec))),
        Arc::new(LocalSpawnRunner),
    )
    .unwrap();
    Arc::new(ExecRuntime {
        registry,
        sandbox_runners: vec![sandbox],
        worker: None,
        resources: ResourceManager::new(8.0, 1e9, BTreeMap::new(), 0),
        sandbox_debug: false,
        kill_delay: None,
        remote: Some(Arc::new(remote)),
        dynamic,
        delay_local: Default::default(),
        allowed_local_actions_regex: None,
        remote_setup_error: None,
    })
}

fn spawn(script: &str, inputs: &[&str], outputs: &[&str], info: &[(&str, &str)]) -> Spawn {
    Spawn {
        mnemonic: "Gen".into(),
        owner_label: "//t:t".into(),
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        inputs: inputs.iter().map(|s| PathFragment::create(s)).collect(),
        outputs: outputs.iter().map(|s| (*s).into()).collect(),
        execution_info: info
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        ..Default::default()
    }
}

fn execroot(root: &Path) -> PathFragment {
    PathFragment::create(root.join("ob/execroot/_main").to_str().unwrap())
}

fn run(rt: &Arc<ExecRuntime>, root: &Path, s: &Spawn) -> Result<zel_sandbox::SpawnResult, String> {
    rt.execute(
        s,
        "Doing Gen //t:t",
        &execroot(root),
        &LocalFileSystem::default(),
        &Reporter::new(),
    )
    .map(|r| r.unwrap())
}

/// An executor that produces `out/a.txt` containing `content` after `delay_ms`.
fn install_executor(server: &FakeReapiServer, content: &'static str, delay_ms: u64) {
    server.set_executor(move |ctx| {
        std::thread::sleep(Duration::from_millis(delay_ms));
        let out = ctx.server.put_blob(content.as_bytes());
        let path = ctx
            .command
            .output_paths
            .first()
            .or(ctx.command.output_files.first())
            .expect("declared output")
            .clone();
        Ok(ActionResult {
            output_files: vec![OutputFile {
                path,
                digest: Some(out),
                ..Default::default()
            }],
            ..Default::default()
        })
    });
}

fn read(root: &Path, rel: &str) -> String {
    std::fs::read_to_string(root.join("ob/execroot/_main").join(rel)).unwrap()
}

#[test]
fn rewinds_remote_producer_when_cas_input_is_evicted() {
    check_rewinds_remote_producer(false, true);
    check_rewinds_remote_producer(true, true);
    check_rewinds_remote_producer(false, false);
    check_rewinds_remote_producer(true, false);
}

#[test]
fn rewinds_evicted_remote_executable_symlink_target() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use zel_analysis::{ActionAnalysisMetadata, Artifact};
    use zel_cmdline::Label;
    use zel_exec::{execute_actions, CompactPersistentActionCache, ExecOptions};

    struct EvictOnce(FakeReapiServer, AtomicBool);
    impl zel_events::ActionListener for EvictOnce {
        fn action_finished(
            &self,
            _: &zel_events::ActionInfo,
            result: &zel_events::ActionResultInfo,
        ) {
            if result.success && !self.1.swap(true, Ordering::SeqCst) {
                self.0
                    .remove_blob(&zel_remote::digest::DigestFn::Sha256.digest(b"executable"));
            }
        }
    }

    let root = tmp("rewind-remote-symlink");
    let server = FakeReapiServer::new();
    server.set_executor(|ctx| {
        let digest = ctx.server.put_blob(b"executable");
        Ok(ActionResult {
            output_files: vec![OutputFile {
                path: ctx.command.output_paths[0].clone(),
                digest: Some(digest),
                is_executable: true,
                ..Default::default()
            }],
            ..Default::default()
        })
    });
    let rt = runtime(
        &root,
        &server,
        true,
        &[
            "--remote_download_outputs=minimal",
            "--noremote_local_fallback",
        ],
        StrategyOptions {
            spawn_strategy: vec!["remote".into()],
            ..Default::default()
        },
        DynamicOptions::default(),
    );
    let owner = Label::parse_canonical("//t:t").unwrap();
    let target = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("target"),
        owner.clone(),
    );
    let link = Artifact::derived("k8-fastbuild", PathFragment::create("link"), owner.clone());
    let producer = ActionAnalysisMetadata::SpawnAction {
        execution_platform: None,
        owner: owner.clone(),
        mnemonic: "Gen".into(),
        progress_message: "Gen".into(),
        argv: vec!["/bin/sh".into(), "-c".into(), "true".into()],
        env: BTreeMap::new().into(),
        inherited_env: Default::default(),
        unset_env: Default::default(),
        inputs: vec![].into(),
        outputs: vec![target.clone()],
        execution_info: BTreeMap::new().into(),
        tools: Vec::new(),
        java_compile: None,
        deferred_command_line: None,
        resource_set: Default::default(),
        execute_unconditionally: false,
        owner_is_tool: false,
        unused_inputs_list: None,
    };
    let symlink = ActionAnalysisMetadata::SymlinkAction {
        owner,
        input_path: target.exec_path.clone().into_fragment(),
        output: link.clone(),
        is_executable: true,
        progress_message: None,
        target_type: zel_analysis::SymlinkTargetType::Unspecified,
    };
    let reporter = Reporter::new();
    reporter.add_action_listener(Arc::new(EvictOnce(server.clone(), AtomicBool::new(false))));
    let result = execute_actions(
        &[&producer, &symlink],
        1,
        false,
        &execroot(&root),
        &LocalFileSystem::default(),
        &CompactPersistentActionCache::new(),
        &reporter,
        &ExecOptions {
            runtime: Some(rt),
            rewind_lost_inputs: true,
            experimental_max_repeated_lost_inputs: 2,
            ..Default::default()
        },
    );
    assert_eq!(result.failed(), 0, "{:?}", result.actions);
    assert_eq!(read(&root, link.exec_path.path_string()), "executable");
    assert_eq!(server.executions(), 2);
}

#[test]
fn reports_lost_top_level_output_without_a_scheduled_producer() {
    use zel_analysis::{ActionAnalysisMetadata, Artifact};
    use zel_cmdline::Label;
    use zel_exec::{
        execute_actions_with_materialization, CompactPersistentActionCache, ExecOptions,
    };

    let root = tmp("orphan-remote-output");
    let server = FakeReapiServer::new();
    install_executor(&server, "orphan", 0);
    let rt = runtime(
        &root,
        &server,
        true,
        &[
            "--remote_download_outputs=minimal",
            "--noremote_local_fallback",
        ],
        StrategyOptions {
            spawn_strategy: vec!["remote".into()],
            ..Default::default()
        },
        DynamicOptions::default(),
    );
    let owner = Label::parse_canonical("//t:t").unwrap();
    let output = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("orphan"),
        owner.clone(),
    );
    let action = ActionAnalysisMetadata::SpawnAction {
        execution_platform: None,
        owner,
        mnemonic: "Gen".into(),
        progress_message: "Gen".into(),
        argv: vec!["/bin/sh".into(), "-c".into(), "true".into()],
        env: BTreeMap::new().into(),
        inherited_env: Default::default(),
        unset_env: Default::default(),
        inputs: vec![].into(),
        outputs: vec![output.clone()],
        execution_info: BTreeMap::new().into(),
        tools: Vec::new(),
        java_compile: None,
        deferred_command_line: None,
        resource_set: Default::default(),
        execute_unconditionally: false,
        owner_is_tool: false,
        unused_inputs_list: None,
    };
    let opts = ExecOptions {
        runtime: Some(rt),
        rewind_lost_inputs: true,
        ..Default::default()
    };
    let cache = CompactPersistentActionCache::new();
    let fs = LocalFileSystem::default();
    let reporter = Reporter::new();
    let first = execute_actions_with_materialization(
        &[&action],
        1,
        false,
        &execroot(&root),
        &fs,
        &cache,
        &reporter,
        &opts,
        &[],
    );
    assert_eq!(first.failed(), 0);
    server.remove_blob(&zel_remote::digest::DigestFn::Sha256.digest(b"orphan"));
    let result = execute_actions_with_materialization(
        &[],
        1,
        false,
        &execroot(&root),
        &fs,
        &cache,
        &reporter,
        &opts,
        &[output.exec_path.path_string().to_string()],
    );
    assert!(result.materialization_error.is_some(), "{result:?}");
}

#[test]
fn rewinds_evicted_remote_outputs_during_and_after_execution() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use zel_analysis::{ActionAnalysisMetadata, Artifact};
    use zel_cmdline::Label;
    use zel_exec::{
        execute_actions_with_materialization, CompactPersistentActionCache, ExecOptions,
    };

    struct EvictAfterSuccess {
        server: FakeReapiServer,
        evicted: AtomicBool,
    }
    impl zel_events::ActionListener for EvictAfterSuccess {
        fn action_finished(
            &self,
            _: &zel_events::ActionInfo,
            result: &zel_events::ActionResultInfo,
        ) {
            if result.success && !self.evicted.swap(true, Ordering::SeqCst) {
                self.server
                    .remove_blob(&zel_remote::digest::DigestFn::Sha256.digest(b"output"));
            }
        }
    }
    for top_level in [false, true] {
        let root = tmp(if top_level {
            "rewind-toplevel"
        } else {
            "rewind-output"
        });
        let server = FakeReapiServer::new();
        let first = Arc::new(AtomicBool::new(true));
        server.set_executor(move |ctx| {
            let digest = ctx.server.put_blob(b"output");
            if !top_level && first.swap(false, Ordering::SeqCst) {
                ctx.server.evict_on_next_read(&digest.hash);
            }
            Ok(ActionResult {
                output_files: vec![OutputFile {
                    path: ctx.command.output_paths[0].clone(),
                    digest: Some(digest),
                    ..Default::default()
                }],
                ..Default::default()
            })
        });
        let strategy = StrategyOptions {
            spawn_strategy: vec!["remote".into()],
            ..Default::default()
        };
        let flags = if top_level {
            vec![
                "--remote_download_outputs=minimal",
                "--noremote_local_fallback",
            ]
        } else {
            vec!["--remote_download_outputs=all", "--noremote_local_fallback"]
        };
        let rt = runtime(
            &root,
            &server,
            true,
            &flags,
            strategy,
            DynamicOptions::default(),
        );
        let owner = Label::parse_canonical("//t:t").unwrap();
        let output = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("output.txt"),
            owner.clone(),
        );
        let action = ActionAnalysisMetadata::SpawnAction {
            execution_platform: None,
            owner,
            mnemonic: "Gen".into(),
            progress_message: "Gen".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), "true".into()],
            env: BTreeMap::new().into(),
            inherited_env: Default::default(),
            unset_env: Default::default(),
            inputs: vec![].into(),
            outputs: vec![output.clone()],
            execution_info: BTreeMap::new().into(),
            tools: Vec::new(),
            java_compile: None,
            deferred_command_line: None,
            resource_set: Default::default(),
            execute_unconditionally: false,
            owner_is_tool: false,
            unused_inputs_list: None,
        };
        let reporter = Reporter::new();
        if top_level {
            reporter.add_action_listener(Arc::new(EvictAfterSuccess {
                server: server.clone(),
                evicted: AtomicBool::new(false),
            }));
        }
        let result = execute_actions_with_materialization(
            &[&action],
            1,
            false,
            &execroot(&root),
            &LocalFileSystem::default(),
            &CompactPersistentActionCache::new(),
            &reporter,
            &ExecOptions {
                runtime: Some(rt),
                rewind_lost_inputs: true,
                experimental_max_repeated_lost_inputs: 2,
                ..Default::default()
            },
            &[output.exec_path.path_string().to_string()],
        );
        assert_eq!(result.failed(), 0, "{:?}", result.actions);
        assert_eq!(read(&root, output.exec_path.path_string()), "output");
        assert_eq!(server.executions(), 2);
    }
}

fn check_rewinds_remote_producer(remote_consumer: bool, rewind: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use zel_analysis::{ActionAnalysisMetadata, Artifact};
    use zel_cmdline::Label;
    use zel_exec::{
        execute_actions_with_materialization, CompactPersistentActionCache, ExecOptions,
    };

    struct EvictOnce {
        server: FakeReapiServer,
        evicted: AtomicBool,
    }
    impl zel_events::ActionListener for EvictOnce {
        fn action_finished(
            &self,
            action: &zel_events::ActionInfo,
            result: &zel_events::ActionResultInfo,
        ) {
            if result.success
                && action.mnemonic == "RemoteProducer"
                && !self.evicted.swap(true, Ordering::SeqCst)
            {
                let digest = zel_remote::digest::DigestFn::Sha256.digest(b"intermediate");
                self.server.remove_blob(&digest);
            }
        }
    }
    let root = tmp(match (remote_consumer, rewind) {
        (true, true) => "rewind-evicted-remote",
        (true, false) => "no-rewind-evicted-remote",
        (false, true) => "rewind-evicted-local",
        (false, false) => "no-rewind-evicted-local",
    });
    let server = FakeReapiServer::new();
    install_executor(&server, "intermediate", 0);
    let strategy = StrategyOptions {
        spawn_strategy: vec!["remote".into()],
        strategy: if remote_consumer {
            Vec::new()
        } else {
            vec![("LocalConsumer".into(), vec!["local".into()])]
        },
        ..Default::default()
    };
    let rt = runtime(
        &root,
        &server,
        true,
        &["--remote_download_outputs=minimal"],
        strategy,
        DynamicOptions::default(),
    );
    let owner = Label::parse_canonical("//t:t").unwrap();
    let intermediate = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("intermediate.txt"),
        owner.clone(),
    );
    let output = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("result.txt"),
        owner.clone(),
    );
    let action = |mnemonic: &str, script: String, inputs: Vec<Artifact>, outputs: Vec<Artifact>| {
        ActionAnalysisMetadata::SpawnAction {
            execution_platform: None,
            owner: owner.clone(),
            mnemonic: mnemonic.into(),
            progress_message: mnemonic.into(),
            argv: vec!["/bin/sh".into(), "-c".into(), script],
            env: BTreeMap::new().into(),
            inherited_env: Default::default(),
            unset_env: Default::default(),
            inputs: inputs.into(),
            outputs,
            execution_info: BTreeMap::new().into(),
            tools: Vec::new(),
            java_compile: None,
            deferred_command_line: None,
            resource_set: Default::default(),
            execute_unconditionally: false,
            owner_is_tool: false,
            unused_inputs_list: None,
        }
    };
    let producer = action(
        "RemoteProducer",
        "true".into(),
        vec![],
        vec![intermediate.clone()],
    );
    let consumer = action(
        "LocalConsumer",
        format!("cat {} > {}", intermediate.exec_path, output.exec_path),
        vec![intermediate],
        vec![output.clone()],
    );
    let reporter = Reporter::new();
    reporter.add_action_listener(Arc::new(EvictOnce {
        server: server.clone(),
        evicted: AtomicBool::new(false),
    }));
    let result = execute_actions_with_materialization(
        &[&producer, &consumer],
        2,
        false,
        &execroot(&root),
        &LocalFileSystem::default(),
        &CompactPersistentActionCache::new(),
        &reporter,
        &ExecOptions {
            runtime: Some(rt),
            rewind_lost_inputs: rewind,
            experimental_max_repeated_lost_inputs: 2,
            ..Default::default()
        },
        &[output.exec_path.path_string().to_string()],
    );
    if rewind {
        assert_eq!(result.failed(), 0, "{:?}", result.actions);
        assert_eq!(read(&root, output.exec_path.path_string()), "intermediate");
        assert_eq!(
            server.executions(),
            if remote_consumer { 3 } else { 2 },
            "producer must execute again, not return a stale cache hit"
        );
    } else {
        let failure = result.actions[1]
            .outcome
            .as_ref()
            .unwrap()
            .failure
            .as_ref()
            .unwrap();
        assert!(failure
            .messages
            .iter()
            .any(|message| message.contains("action rewinding is disabled")));
        assert_eq!(server.executions(), 1);
    }
}

#[test]
fn remote_strategy_executes_remotely_then_hits_the_remote_cache() {
    let root = tmp("remote");
    let server = FakeReapiServer::new();
    install_executor(&server, "remote-made", 0);
    let so = StrategyOptions {
        spawn_strategy: vec!["remote".into()],
        ..Default::default()
    };
    let rt = runtime(
        &root,
        &server,
        true,
        &["--remote_download_outputs=all"],
        so,
        DynamicOptions::default(),
    );
    let s = spawn("echo local > out/a.txt", &[], &["out/a.txt"], &[]);
    let r = run(&rt, &root, &s).unwrap();
    assert_eq!(
        r.status,
        SpawnStatus::Success,
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(r.runner_name, "remote");
    assert_eq!(read(&root, "out/a.txt"), "remote-made");
    assert_eq!(server.executions(), 1);
    std::fs::remove_file(root.join("ob/execroot/_main/out/a.txt")).unwrap();
    let r = run(&rt, &root, &s).unwrap();
    assert_eq!(r.runner_name, "remote cache hit");
    assert_eq!(server.executions(), 1);
}

#[test]
fn coverage_artifacts_are_materialized_in_minimal_download_mode() {
    let root = tmp("coverage-materialize");
    let er = root.join("ob/execroot/_main");
    let server = FakeReapiServer::new();
    server.set_executor(|ctx| {
        let path = ctx
            .command
            .output_paths
            .iter()
            .find(|path| path.ends_with("coverage.dat"))
            .expect("coverage output")
            .clone();
        let digest = ctx.server.put_blob(b"remote coverage");
        Ok(ActionResult {
            output_files: vec![OutputFile {
                path,
                digest: Some(digest),
                ..Default::default()
            }],
            ..Default::default()
        })
    });
    let opts = StrategyOptions {
        spawn_strategy: vec!["remote".into()],
        ..Default::default()
    };
    let rt = runtime(
        &root,
        &server,
        true,
        &["--remote_download_outputs=minimal"],
        opts,
        DynamicOptions::default(),
    );
    let setup = er.join("test-setup.sh");
    zel_exec::test_runner::install_test_setup(&setup).unwrap();
    let spec = zel_exec::test_runner::TestSpec {
        label: "//pkg:coverage_test".into(),
        exe_path: er.join("bin/coverage_test"),
        exe_runfiles_path: "bin/coverage_test".into(),
        runfiles_dir: er.join("bin/coverage_test.runfiles"),
        exec_root: er.clone(),
        workspace_name: "_main".into(),
        test_log_dir: er.join("bazel-out/testlogs/pkg/coverage_test"),
        size: "small".into(),
        timeout_secs: 30,
        shard_count: 0,
        runs_per_test: 1,
        flaky_attempts: 1,
        runs_per_test_detects_flakes: false,
        cancel_concurrent_tests: zel_exec::test_runner::CancelConcurrentTests::Never,
        run_under: None,
        args: vec![],
        env: BTreeMap::new(),
        base_env: Default::default(),
        test_filter: None,
        coverage: true,
        coverage_script: None,
        lcov_merger: None,
        coverage_manifest: None,
        zip_undeclared_outputs: false,
        setup_script: setup,
        kill_delay_ms: None,
        test_tmpdir: None,
        check_sharding_support: false,
        test_runner_fail_fast: false,
        unresolved_symlink_inputs: Default::default(),
    };
    let reporter = Reporter::new();
    let test_exec = zel_exec::test_runner::TestExec {
        runtime: &rt,
        reporter: &reporter,
        inputs: vec![],
        execution_info: BTreeMap::new(),
        resources: zel_exec::resources::ResourceSet::default(),
        announce_subcommands: false,
        config_checksum: "deadbeef".into(),
        cache_results: false,
        exclusive: false,
        xml_generator: None,
        rule_class: String::new(),
        execution_platform: None,
        streamed_out: None,
    };

    let result = zel_exec::test_runner::run_test_in(&spec, Some(&test_exec)).unwrap();
    assert!(result.status.is_passed());
    assert_eq!(
        std::fs::read(spec.test_log_dir.join("coverage.dat")).unwrap(),
        b"remote coverage"
    );
}

#[test]
fn remote_is_not_usable_without_an_executor_or_for_local_spawns() {
    let root = tmp("noexec");
    let server = FakeReapiServer::new();
    let so = StrategyOptions {
        spawn_strategy: vec!["remote".into()],
        ..Default::default()
    };
    let rt = runtime(&root, &server, false, &[], so, DynamicOptions::default());
    let e = run(&rt, &root, &spawn("true", &[], &[], &[])).unwrap_err();
    assert!(
        e.contains("Gen spawn cannot be executed with any of the available strategies: [remote]"),
        "{e}"
    );

    let so = StrategyOptions {
        spawn_strategy: vec!["remote".into(), "local".into()],
        ..Default::default()
    };
    let rt = runtime(&root, &server, true, &[], so, DynamicOptions::default());
    install_executor(&server, "remote-made", 0);
    // `local` execution requirement: skips remote, runs locally.
    let r = run(
        &rt,
        &root,
        &spawn(
            "echo here > out/l.txt",
            &[],
            &["out/l.txt"],
            &[("local", "")],
        ),
    )
    .unwrap();
    assert_eq!(r.runner_name, "local");
    assert_eq!(read(&root, "out/l.txt"), "here\n");
    assert_eq!(server.executions(), 0);
}

#[test]
fn remote_cache_wraps_local_strategies() {
    let root = tmp("cache");
    let server = FakeReapiServer::new();
    let so = StrategyOptions {
        spawn_strategy: vec!["local".into()],
        ..Default::default()
    };
    let rt = runtime(
        &root,
        &server,
        false,
        &["--remote_download_outputs=all"],
        so,
        DynamicOptions::default(),
    );
    let s = spawn("echo built >> out/a.txt; echo hi", &[], &["out/a.txt"], &[]);
    let r = run(&rt, &root, &s).unwrap();
    assert_eq!(r.runner_name, "local");
    assert_eq!(read(&root, "out/a.txt"), "built\n");
    assert_eq!(server.ac_count(), 1, "result uploaded");
    std::fs::remove_file(root.join("ob/execroot/_main/out/a.txt")).unwrap();
    let r = run(&rt, &root, &s).unwrap();
    assert_eq!(r.runner_name, "remote cache hit");
    assert_eq!(
        read(&root, "out/a.txt"),
        "built\n",
        "restored from cache, script not rerun"
    );
    assert_eq!(String::from_utf8_lossy(&r.stdout), "hi\n");
}

/// Like [`run`], for a caller that has not reserved the spawn's local resources.
fn run_unreserved(
    rt: &Arc<ExecRuntime>,
    root: &Path,
    s: &Spawn,
) -> Result<zel_sandbox::SpawnResult, String> {
    let hooks = zel_sandbox::ExecHooks {
        lazy_local_resources: true,
        ..Default::default()
    };
    rt.execute_with_hooks(
        s,
        "Doing Gen //t:t",
        &execroot(root),
        &LocalFileSystem::default(),
        &Reporter::new(),
        &hooks,
    )
    .map(|r| r.unwrap())
}

#[test]
fn a_cache_hit_does_not_wait_for_local_resources_but_a_local_run_does() {
    let root = tmp("slots");
    let server = FakeReapiServer::new();
    let so = StrategyOptions {
        spawn_strategy: vec!["local".into()],
        ..Default::default()
    };
    let rt = runtime(
        &root,
        &server,
        false,
        &["--remote_download_outputs=all"],
        so,
        DynamicOptions::default(),
    );
    let mut hit = spawn("echo built >> out/a.txt", &[], &["out/a.txt"], &[]);
    hit.local_resources = zel_sandbox::LocalResources(
        [("cpu".to_string(), 1.0), ("memory".to_string(), 250.0)].into(),
    );
    assert_eq!(
        run_unreserved(&rt, &root, &hit).unwrap().runner_name,
        "local"
    );
    std::fs::remove_file(root.join("ob/execroot/_main/out/a.txt")).unwrap();

    // Every CPU is taken by something else.
    let all = zel_exec::resources::ResourceSet {
        cpu: 8.0,
        ..zel_exec::resources::ResourceSet::default_action()
    };
    let held = rt.resources.acquire(&all).unwrap();
    let r = run_unreserved(&rt, &root, &hit).unwrap();
    assert_eq!(r.runner_name, "remote cache hit", "served without a slot");

    let mut miss = spawn("echo other >> out/b.txt", &[], &["out/b.txt"], &[]);
    miss.local_resources = hit.local_resources.clone();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker = {
        let (rt, root, done) = (rt.clone(), root.clone(), done.clone());
        std::thread::spawn(move || {
            let r = run_unreserved(&rt, &root, &miss).unwrap();
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            r
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(
        !done.load(std::sync::atomic::Ordering::SeqCst),
        "a spawn that must run locally waits for a slot"
    );
    drop(held);
    assert_eq!(worker.join().unwrap().runner_name, "local");

    // A caller that already holds the reservation (a test) is not asked for it again.
    let held = rt.resources.acquire(&all).unwrap();
    let mut reserved = spawn("echo third >> out/c.txt", &[], &["out/c.txt"], &[]);
    reserved.local_resources = hit.local_resources;
    assert_eq!(run(&rt, &root, &reserved).unwrap().runner_name, "local");
    drop(held);
}

fn dynamic_opts() -> StrategyOptions {
    StrategyOptions {
        spawn_strategy: vec!["dynamic".into()],
        ..Default::default()
    }
    .with_dynamic(&["sandboxed".to_string()], &[])
    .unwrap()
}

#[test]
fn dynamic_remote_wins_and_kills_the_slow_local_branch() {
    let root = tmp("dynremote");
    let server = FakeReapiServer::new();
    install_executor(&server, "from-remote", 20);
    let rt = runtime(
        &root,
        &server,
        true,
        &["--remote_download_outputs=all"],
        dynamic_opts(),
        DynamicOptions::default(),
    );
    // The local branch would take 20s and write a different result.
    let s = spawn(
        "sleep 20; echo from-local > out/a.txt",
        &[],
        &["out/a.txt"],
        &[],
    );
    let t = Instant::now();
    let r = run(&rt, &root, &s).unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(10),
        "local branch was not cancelled: {:?}",
        t.elapsed()
    );
    assert_eq!(r.status, SpawnStatus::Success);
    assert_eq!(r.runner_name, "remote");
    assert_eq!(read(&root, "out/a.txt"), "from-remote");
}

#[test]
fn dynamic_local_wins_and_remote_never_writes_outputs() {
    let root = tmp("dynlocal");
    let server = FakeReapiServer::new();
    install_executor(&server, "from-remote", 700);
    let rt = runtime(
        &root,
        &server,
        true,
        &["--remote_download_outputs=all"],
        dynamic_opts(),
        DynamicOptions::default(),
    );
    let s = spawn("echo from-local > out/a.txt", &[], &["out/a.txt"], &[]);
    let r = run(&rt, &root, &s).unwrap();
    assert_eq!(r.runner_name, "processwrapper-sandbox");
    assert_eq!(read(&root, "out/a.txt"), "from-local\n");
    // Let the abandoned remote branch finish: it must not touch the exec root.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(read(&root, "out/a.txt"), "from-local\n");
}

#[test]
fn dynamic_exclude_tools_runs_tool_spawns_remotely_only() {
    for (exclude_tools, tool, want_runner, want_out) in [
        (true, true, "remote", "from-remote"),
        // Not a tool, or the flag is off: the instant local branch wins the race.
        (true, false, "processwrapper-sandbox", "from-local\n"),
        (false, true, "processwrapper-sandbox", "from-local\n"),
    ] {
        let root = tmp("dynexcludetools");
        let server = FakeReapiServer::new();
        install_executor(&server, "from-remote", 700);
        let rt = runtime(
            &root,
            &server,
            true,
            &["--remote_download_outputs=all"],
            dynamic_opts(),
            DynamicOptions {
                exclude_tools,
                ..DynamicOptions::default()
            },
        );
        let mut s = spawn("echo from-local > out/a.txt", &[], &["out/a.txt"], &[]);
        s.owner_is_tool = tool;
        let r = run(&rt, &root, &s).unwrap();
        assert_eq!(
            r.runner_name, want_runner,
            "exclude={exclude_tools} tool={tool}"
        );
        assert_eq!(read(&root, "out/a.txt"), want_out);
    }
}

#[test]
fn dynamic_with_only_one_branch_runs_it_directly() {
    let root = tmp("dynone");
    let server = FakeReapiServer::new();
    install_executor(&server, "from-remote", 0);
    let rt = runtime(
        &root,
        &server,
        true,
        &["--remote_download_outputs=all"],
        dynamic_opts(),
        DynamicOptions::default(),
    );
    let r = run(
        &rt,
        &root,
        &spawn(
            "echo x > out/a.txt",
            &[],
            &["out/a.txt"],
            &[("no-remote", "")],
        ),
    )
    .unwrap();
    assert_eq!(r.runner_name, "processwrapper-sandbox");
    let r = run(
        &rt,
        &root,
        &spawn(
            "echo x > out/b.txt",
            &[],
            &["out/b.txt"],
            &[("no-local", "")],
        ),
    )
    .unwrap();
    assert_eq!(r.runner_name, "remote");
    // `getExecutionPolicy` checks `no-remote` first, so a spawn with both tags is local-only.
    let r = run(
        &rt,
        &root,
        &spawn("true", &[], &[], &[("no-local", ""), ("no-remote", "")]),
    )
    .unwrap();
    assert_eq!(r.runner_name, "processwrapper-sandbox");
}

#[test]
fn dynamic_failing_local_branch_wins_the_race_with_its_failure() {
    let root = tmp("dynfail");
    let server = FakeReapiServer::new();
    install_executor(&server, "from-remote", 1500);
    let rt = runtime(
        &root,
        &server,
        true,
        &["--remote_download_outputs=all"],
        dynamic_opts(),
        DynamicOptions::default(),
    );
    let r = run(&rt, &root, &spawn("exit 3", &[], &["out/a.txt"], &[])).unwrap();
    assert_eq!(r.exit_code, 3);
    assert_eq!(r.status, SpawnStatus::NonZeroExit);
}

#[test]
fn dynamic_ignores_local_signal_failures_in_favor_of_remote() {
    let root = tmp("dynsig");
    let server = FakeReapiServer::new();
    install_executor(&server, "from-remote", 600);
    let dynamic = DynamicOptions {
        ignore_local_signals: vec![9],
        ..Default::default()
    };
    let rt = runtime(
        &root,
        &server,
        true,
        &["--remote_download_outputs=all"],
        dynamic_opts(),
        dynamic,
    );
    let r = run(&rt, &root, &spawn("kill -9 $$", &[], &["out/a.txt"], &[])).unwrap();
    assert_eq!(r.runner_name, "remote");
    assert_eq!(read(&root, "out/a.txt"), "from-remote");
}

#[test]
fn dynamic_strategy_flags_are_validated() {
    let av = StrategyAvailability {
        process_wrapper_sandbox: true,
        dynamic: true,
        remote: true,
        ..Default::default()
    };
    let o = StrategyOptions::default()
        .with_dynamic(&["dynamic".to_string()], &[])
        .unwrap();
    let e = SpawnStrategyRegistry::build(&o, &av).unwrap_err();
    assert_eq!(e, "Cannot use strategy [dynamic, dynamic_worker] in flag --dynamic_local_strategy as it would create a cycle during execution");
    let o = StrategyOptions::default()
        .with_dynamic(&["Javac=worker,bogus".to_string()], &[])
        .unwrap();
    let e = SpawnStrategyRegistry::build(&o, &av).unwrap_err();
    assert!(e.starts_with("'bogus' was requested for local mnemonic Javac but no strategy with that identifier was registered. Valid values are: ["), "{e}");
    let o = StrategyOptions {
        remote_local_fallback_strategy: "nope".into(),
        ..Default::default()
    };
    let e = SpawnStrategyRegistry::build(&o, &av).unwrap_err();
    assert!(
        e.starts_with("'nope' was requested for remote fallback strategy"),
        "{e}"
    );
}

#[test]
fn execute_with_hooks_forwards_stream_cancel_and_progress_through_dynamic() {
    let root = tmp("dyn-hooks");
    let server = FakeReapiServer::new();
    install_executor(&server, "from-remote", 5000);
    let so = StrategyOptions {
        spawn_strategy: vec!["dynamic".into()],
        local_lockfree_output: true,
        ..Default::default()
    }
    .with_dynamic(&["standalone".to_string()], &[])
    .unwrap();
    let rt = runtime(
        &root,
        &server,
        true,
        &["--remote_download_outputs=all"],
        so,
        DynamicOptions {
            local_lockfree_output: true,
            ..Default::default()
        },
    );

    // 1. Single-branch dynamic (`no-remote`) on a `TestRunner` spawn forwards `stream_out`
    //    live and emits the `Progress` fallback event ("Testing //t:t").
    let mut test_sp = spawn(
        "echo STREAMED_THROUGH_DYNAMIC && echo ok > out/t.txt",
        &[],
        &["out/t.txt"],
        &[("no-remote", "")],
    );
    test_sp.mnemonic = "TestRunner".into();
    let streamed = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let streamed_cb = streamed.clone();
    let hooks = zel_sandbox::ExecHooks {
        stream_out: Some(Arc::new(move |chunk: &[u8]| {
            streamed_cb.lock().unwrap().extend_from_slice(chunk);
        })),
        ..Default::default()
    };
    let rep = Reporter::new();
    let r = rt
        .execute_with_hooks(
            &test_sp,
            "Testing //t:t",
            &execroot(&root),
            &LocalFileSystem::default(),
            &rep,
            &hooks,
        )
        .unwrap()
        .unwrap();
    assert_eq!(r.status, SpawnStatus::Success);
    assert_eq!(
        String::from_utf8_lossy(&streamed.lock().unwrap()),
        "STREAMED_THROUGH_DYNAMIC\n"
    );
    assert!(
        rep.events().iter().any(|ev| {
            ev.kind == zel_events::EventKind::Progress && ev.message == "Testing //t:t"
        }),
        "expected Progress event from execute_with_hooks: {:?}",
        rep.events()
    );

    // 2. Two-branch dynamic race forwards outer `hooks.cancel` and interrupts the running local branch.
    let started = root.join("ob/execroot/_main/local_started");
    let slow_sp = spawn(
        &format!(
            "touch '{}' && sleep 20 && echo done > out/c.txt",
            started.display()
        ),
        &[],
        &["out/c.txt"],
        &[],
    );
    let cancel = zel_sandbox::process_wrapper::CancelFlag::default();
    let cancel_trigger = cancel.clone();
    let t = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !started.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            cancel_trigger.cancel();
        });
        let cancel_hooks = zel_sandbox::ExecHooks {
            cancel: Some(cancel),
            ..Default::default()
        };
        let err = rt
            .execute_with_hooks(
                &slow_sp,
                "Doing Gen //t:t",
                &execroot(&root),
                &LocalFileSystem::default(),
                &Reporter::new(),
                &cancel_hooks,
            )
            .unwrap()
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    });
    assert!(
        t.elapsed() < Duration::from_secs(5),
        "outer cancel must promptly stop dynamic spawn: {:?}",
        t.elapsed()
    );
}

#[test]
fn dynamic_lockfree_local_loser_cleans_partial_outputs_before_remote_publishes_and_non_lockfree_preserves_outputs(
) {
    let root = tmp("dyn-lockfree");
    let server = FakeReapiServer::new();
    let started = root.join("ob/execroot/_main/lockfree_wrote_garbage");
    let started_remote = started.clone();
    server.set_executor(move |ctx| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !started_remote.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let out = ctx.server.put_blob(b"clean-from-remote");
        Ok(ActionResult {
            output_files: vec![OutputFile {
                path: "out/a.txt".to_string(),
                digest: Some(out),
                ..Default::default()
            }],
            ..Default::default()
        })
    });
    let so = StrategyOptions {
        spawn_strategy: vec!["dynamic".into()],
        local_lockfree_output: true,
        ..Default::default()
    }
    .with_dynamic(&["standalone".to_string()], &[])
    .unwrap();
    let rt = runtime(
        &root,
        &server,
        true,
        &["--remote_download_outputs=all"],
        so,
        DynamicOptions {
            local_lockfree_output: true,
            ..Default::default()
        },
    );
    // Local lockfree branch writes garbage to both `out/a.txt` and optional `out/extra.txt`, then sleeps;
    // remote wins, cancels local, waits on `local_done` while local cleans partial outputs, and then
    // publishes `clean-from-remote` to `out/a.txt`.
    let mut s = spawn(
        &format!(
            "printf partial-local > out/a.txt && printf partial-extra > out/extra.txt && touch '{}' && sleep 20",
            started.display()
        ),
        &[],
        &["out/a.txt", "out/extra.txt"],
        &[],
    );
    s.optional_outputs = vec!["out/extra.txt".into()];
    let r = run(&rt, &root, &s).unwrap();
    assert_eq!(r.runner_name, "remote");
    assert_eq!(read(&root, "out/a.txt"), "clean-from-remote");
    assert!(
        !root.join("ob/execroot/_main/out/extra.txt").exists(),
        "local loser's partial optional output must be cleaned before remote completes"
    );

    // Non-lockfree local execution (`local_lockfree_output = false`) and pre-start negative timeout
    // must NOT delete pre-existing files at `spawn.outputs` (`LocalSpawnRunner.java` parity).
    let er_path = root.join("ob/execroot/_main");
    let keep_file = er_path.join("out/keep.txt");
    std::fs::write(&keep_file, "preexisting").unwrap();
    let mut neg_sp = spawn("true", &[], &["out/keep.txt"], &[("timeout", "-1")]);
    neg_sp.outputs = vec!["out/keep.txt".into()];
    let reject_hooks = zel_sandbox::ExecHooks {
        local_lockfree_output: true,
        lock_outputs: Some(Arc::new(|_| false)),
        ..Default::default()
    };
    let err = zel_sandbox::execute_spawn_local_with(
        &neg_sp,
        &execroot(&root),
        &LocalFileSystem::default(),
        &reject_hooks,
    )
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    assert_eq!(
        std::fs::read_to_string(&keep_file).unwrap(),
        "preexisting",
        "pre-start negative timeout must not delete pre-existing output"
    );

    let cancel_started = er_path.join("non_lockfree_started");
    let cancel_sp = spawn(
        &format!("touch '{}' && sleep 20", cancel_started.display()),
        &[],
        &["out/keep.txt"],
        &[],
    );
    let cancel = zel_sandbox::process_wrapper::CancelFlag::default();
    let cancel_bg = cancel.clone();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cancel_started.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            cancel_bg.cancel();
        });
        let non_lockfree_hooks = zel_sandbox::ExecHooks {
            cancel: Some(cancel),
            local_lockfree_output: false,
            ..Default::default()
        };
        let err = zel_sandbox::execute_spawn_local_with(
            &cancel_sp,
            &execroot(&root),
            &LocalFileSystem::default(),
            &non_lockfree_hooks,
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    });
    assert_eq!(
        std::fs::read_to_string(&keep_file).unwrap(),
        "preexisting",
        "non-lockfree cancellation must not delete pre-existing output"
    );
}

#[test]
fn outer_cancel_while_remote_waits_for_local_done_prevents_remote_publish() {
    let root = tmp("dyn-outer-cancel-remote-wait");
    let server = FakeReapiServer::new();
    let er_path = root.join("ob/execroot/_main");
    let local_started = er_path.join("local_started");
    let got_term = er_path.join("local_got_term");
    let release_local = er_path.join("release_local");
    let local_exited = er_path.join("local_exited");

    let local_started_remote = local_started.clone();
    server.set_executor(move |ctx| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !local_started_remote.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let out = ctx.server.put_blob(b"remote-should-not-publish");
        Ok(ActionResult {
            output_files: vec![OutputFile {
                path: "out/a.txt".to_string(),
                digest: Some(out),
                ..Default::default()
            }],
            ..Default::default()
        })
    });

    let so = StrategyOptions {
        spawn_strategy: vec!["dynamic".into()],
        local_lockfree_output: true,
        ..Default::default()
    }
    .with_dynamic(&["standalone".to_string()], &[])
    .unwrap();
    let rt = runtime(
        &root,
        &server,
        true,
        &["--remote_download_outputs=all"],
        so,
        DynamicOptions {
            local_lockfree_output: true,
            ..Default::default()
        },
    );

    // Local traps SIGTERM (delivered only when the remote branch wins `Race` and cancels local,
    // blocking on `local_done`). Outer cancellation then fires while remote is waiting on
    // `local_done`, before local finishes cleanup.
    let mut sp = spawn(
        &format!(
            "trap 'touch \"{got}\"; while [ ! -f \"{rel}\" ]; do sleep 0.02; done; touch \"{exited}\"; exit 0' TERM; \
             touch \"{started}\"; \
             while :; do sleep 0.05; done",
            got = got_term.display(),
            rel = release_local.display(),
            exited = local_exited.display(),
            started = local_started.display(),
        ),
        &[],
        &["out/a.txt"],
        &[("supports-graceful-termination", "")],
    );
    sp.kill_delay = Some(Duration::from_secs(5));

    let outer_cancel = zel_sandbox::process_wrapper::CancelFlag::default();
    let outer_cancel_trigger = outer_cancel.clone();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !got_term.exists() {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for remote branch to win lock and send SIGTERM to local"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            outer_cancel_trigger.cancel();
            std::thread::sleep(Duration::from_millis(50));
            std::fs::write(&release_local, b"go").unwrap();
        });
        let hooks = zel_sandbox::ExecHooks {
            cancel: Some(outer_cancel),
            ..Default::default()
        };
        let err = rt
            .execute_with_hooks(
                &sp,
                "Doing Gen //t:t",
                &execroot(&root),
                &LocalFileSystem::default(),
                &Reporter::new(),
                &hooks,
            )
            .unwrap()
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    });

    assert!(
        local_exited.exists(),
        "dynamic execution must wait for local branch cleanup before returning Interrupted"
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !er_path.join("out/a.txt").exists(),
        "cancelled dynamic spawn must not publish remote outputs after waiting on local_done"
    );
}

#[test]
fn bwob_zero_remote_cache_ttl_succeeds_post_execution_and_reexecutes_next_invocation() {
    use zel_analysis::{ActionAnalysisMetadata, Artifact};
    use zel_cmdline::Label;
    use zel_exec::action_cache::CompactPersistentActionCache;
    use zel_exec::{execute_action_with, ExecOptions};

    let root = tmp("bwob_zero_ttl");
    let server = FakeReapiServer::new();
    install_executor(&server, "from-remote", 0);
    let opts = StrategyOptions {
        spawn_strategy: vec!["remote".into()],
        ..Default::default()
    };
    let rt_zero = runtime(
        &root,
        &server,
        true,
        &[
            "--remote_download_outputs=minimal",
            "--experimental_remote_cache_ttl=0s",
        ],
        opts.clone(),
        DynamicOptions::default(),
    );

    let owner = Label::parse_canonical("//t:t").unwrap();
    let out_art = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("out/a.txt"),
        owner.clone(),
    );
    let action = ActionAnalysisMetadata::SpawnAction {
        execution_platform: None,
        owner,
        mnemonic: "Gen".into(),
        progress_message: "Doing Gen //t:t".into(),
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("echo from-local > {}", out_art.exec_path),
        ],
        env: BTreeMap::new().into(),
        inherited_env: Default::default(),
        unset_env: Default::default(),
        inputs: vec![].into(),
        outputs: vec![out_art.clone()],
        execution_info: BTreeMap::new().into(),
        tools: Vec::new(),
        java_compile: None,
        deferred_command_line: None,
        resource_set: Default::default(),
        execute_unconditionally: false,
        owner_is_tool: false,
        unused_inputs_list: None,
    };

    let fs = LocalFileSystem::default();
    let er = execroot(&root);
    let ac = CompactPersistentActionCache::new();
    let exec_opts_zero = ExecOptions {
        runtime: Some(rt_zero),
        ..Default::default()
    };

    // First build with `--experimental_remote_cache_ttl=0s`: post-execution output check must
    // succeed even though `expires_at <= now` and the output is unmaterialized on disk.
    let first = execute_action_with(&action, &er, &fs, &ac, &Reporter::new(), &exec_opts_zero)
        .expect("execute_action_with");
    assert!(
        first.failure.is_none(),
        "unexpected failure: {:?}",
        first.failure
    );
    assert!(!first.cache_hit);
    assert!(
        !root
            .join("ob/execroot/_main")
            .join(out_art.exec_path.path_string())
            .exists(),
        "minimal mode must keep output unmaterialized"
    );
    let recorded = ac
        .get_entry(out_art.exec_path.path_string())
        .expect("action cache entry recorded");
    assert!(
        !recorded.files[out_art.exec_path.path_string()].is_empty(),
        "recorded remote digest must be non-empty even when ttl=0s"
    );

    // Subsequent check with `ttl=0s`: expired remote metadata is not trusted by
    // `ActionCacheChecker.mustExecute`, so the action is not skipped as `UpToDate`.
    let second = execute_action_with(&action, &er, &fs, &ac, &Reporter::new(), &exec_opts_zero)
        .expect("second execute_action_with");
    assert!(second.failure.is_none());
    assert!(
        !second.cache_hit,
        "expired remote metadata must not satisfy pre-execution local action cache check"
    );

    // Contrast with a positive TTL (`3h`): first run populates lazy metadata with unexpired TTL,
    // and the second run is skipped as `UpToDate` via `ActionCacheChecker`.
    let rt_alive = runtime(
        &root,
        &server,
        true,
        &[
            "--remote_download_outputs=minimal",
            "--experimental_remote_cache_ttl=3h",
        ],
        opts,
        DynamicOptions::default(),
    );
    let ac_alive = CompactPersistentActionCache::new();
    let exec_opts_alive = ExecOptions {
        runtime: Some(rt_alive),
        ..Default::default()
    };
    let alive1 = execute_action_with(
        &action,
        &er,
        &fs,
        &ac_alive,
        &Reporter::new(),
        &exec_opts_alive,
    )
    .unwrap();
    assert!(alive1.failure.is_none());
    assert!(!alive1.cache_hit);
    let alive2 = execute_action_with(
        &action,
        &er,
        &fs,
        &ac_alive,
        &Reporter::new(),
        &exec_opts_alive,
    )
    .unwrap();
    assert!(alive2.failure.is_none());
    assert!(
        alive2.cache_hit,
        "unexpired remote metadata must hit local action cache"
    );
}

#[test]
fn persisted_remote_outputs_survive_a_server_restart_until_their_lease_expires() {
    use zel_analysis::{ActionAnalysisMetadata, Artifact};
    use zel_cmdline::Label;
    use zel_exec::action_cache::CompactPersistentActionCache;
    use zel_exec::{execute_action_with, ExecOptions};

    let root = tmp("persisted_remote_outputs");
    let server = FakeReapiServer::new();
    install_executor(&server, "from-remote", 0);
    let opts = StrategyOptions {
        spawn_strategy: vec!["remote".into()],
        ..Default::default()
    };
    let owner = Label::parse_canonical("//t:t").unwrap();
    let out_art = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("out/a.txt"),
        owner.clone(),
    );
    let action = ActionAnalysisMetadata::SpawnAction {
        execution_platform: None,
        owner,
        mnemonic: "Gen".into(),
        progress_message: "Doing Gen //t:t".into(),
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("echo from-local > {}", out_art.exec_path),
        ],
        env: BTreeMap::new().into(),
        inherited_env: Default::default(),
        unset_env: Default::default(),
        inputs: vec![].into(),
        outputs: vec![out_art.clone()],
        execution_info: BTreeMap::new().into(),
        tools: Vec::new(),
        java_compile: None,
        deferred_command_line: None,
        resource_set: Default::default(),
        execute_unconditionally: false,
        owner_is_tool: false,
        unused_inputs_list: None,
    };
    let key = out_art.exec_path.path_string();
    let fs = LocalFileSystem::default();
    let er = execroot(&root);
    let exec_opts = |ttl: &str| ExecOptions {
        runtime: Some(runtime(
            &root,
            &server,
            true,
            &[
                "--remote_download_outputs=minimal",
                &format!("--experimental_remote_cache_ttl={ttl}"),
            ],
            opts.clone(),
            DynamicOptions::default(),
        )),
        ..Default::default()
    };

    // The first server runs the action remotely and persists the action cache.
    let ac1 = CompactPersistentActionCache::new();
    let first =
        execute_action_with(&action, &er, &fs, &ac1, &Reporter::new(), &exec_opts("3h")).unwrap();
    assert!(first.failure.is_none() && !first.cache_hit);
    let cache_file = PathFragment::create(root.join("action_cache.bin").to_str().unwrap());
    ac1.save_to_disk(&fs, &cache_file).unwrap();
    let entry = ac1.get_entry(key).unwrap();
    assert_eq!(entry.remote_outputs.len(), 1);

    // A restarted server knows the output only from the persisted entry and trusts it.
    let ac2 = CompactPersistentActionCache::load_from_disk(&fs, &cache_file);
    assert_eq!(ac2.get_entry(key).unwrap(), entry);
    let second =
        execute_action_with(&action, &er, &fs, &ac2, &Reporter::new(), &exec_opts("3h")).unwrap();
    assert!(
        second.cache_hit,
        "an unexpired persisted remote output must satisfy the action cache check"
    );

    // Once the lease has expired the persisted metadata is not trusted any more.
    let ac3 = CompactPersistentActionCache::load_from_disk(&fs, &cache_file);
    let mut stale = (*ac3.get_entry(key).unwrap()).clone();
    for o in stale.remote_outputs.values_mut() {
        o.expires_at_ms = 1;
    }
    ac3.put_entry(key, stale);
    let third =
        execute_action_with(&action, &er, &fs, &ac3, &Reporter::new(), &exec_opts("3h")).unwrap();
    assert!(!third.cache_hit, "an expired lease must re-run the action");
}

#[test]
fn hybrid_tree_artifact_digest_matches_materialized_path_digest_and_invalidates_on_local_edits() {
    use zel_analysis::{ActionAnalysisMetadata, Artifact};
    use zel_cmdline::Label;
    use zel_exec::action_cache::CompactPersistentActionCache;
    use zel_exec::digest::DigestFunction;
    use zel_exec::{execute_action_with, path_digest, ExecOptions};
    use zel_proto::reapi::{Directory, DirectoryNode, FileNode, Message, OutputDirectory, Tree};

    let root = tmp("hybrid_tree");
    let server = FakeReapiServer::new();

    // Remote executor produces a tree artifact `out_tree` containing:
    // - `empty.txt` (size 0 -> materialized locally on disk)
    // - `matched.log` (matches `--remote_download_regex` -> materialized locally on disk)
    // - `remote_top.bin` (unmaterialized -> tracked in `lazy`)
    // - `sub/empty_sub` (empty directory -> created locally on disk)
    // - `sub/remote_nested.bin` (unmaterialized -> tracked in `lazy`)
    server.set_executor(move |ctx| {
        let path = ctx
            .command
            .output_paths
            .first()
            .or(ctx.command.output_directories.first())
            .or(ctx.command.output_files.first())
            .expect("declared output")
            .clone();
        if path.ends_with("consumer_done.txt") {
            let d_done = ctx.server.put_blob(b"ok\n");
            return Ok(ActionResult {
                output_files: vec![OutputFile {
                    path,
                    digest: Some(d_done),
                    ..Default::default()
                }],
                ..Default::default()
            });
        }
        if path.ends_with("args_consumer.txt") {
            let param = ctx.command.arguments.last().unwrap().strip_prefix('@').unwrap();
            let mut digest = ctx.action.input_root_digest.clone().unwrap();
            let mut parts = param.split('/').peekable();
            while let Some(part) = parts.next() {
                let bytes = ctx.server.get_blob(&digest).unwrap();
                let directory = Directory::decode(bytes.as_slice()).unwrap();
                if parts.peek().is_none() {
                    let file = directory.files.iter().find(|f| f.name == part).unwrap();
                    let content = ctx.server.get_blob(file.digest.as_ref().unwrap()).unwrap();
                    assert_eq!(
                        String::from_utf8(content).unwrap(),
                        "bazel-out/k8-fastbuild/bin/out_tree/empty.txt\nbazel-out/k8-fastbuild/bin/out_tree/matched.log\nbazel-out/k8-fastbuild/bin/out_tree/remote_top.bin\nbazel-out/k8-fastbuild/bin/out_tree/sub/remote_nested.bin\n"
                    );
                } else {
                    digest = directory
                        .directories
                        .iter()
                        .find(|d| d.name == part)
                        .unwrap()
                        .digest
                        .clone()
                        .unwrap();
                }
            }
            let digest = ctx.server.put_blob(b"ok\n");
            return Ok(ActionResult {
                output_files: vec![OutputFile { path, digest: Some(digest), ..Default::default() }],
                ..Default::default()
            });
        }
        let d_empty = ctx.server.put_blob(b"");
        let d_matched = ctx.server.put_blob(b"matched-log-bytes");
        let d_remote_top = ctx.server.put_blob(b"remote-top-payload");
        let d_remote_nested = ctx.server.put_blob(b"remote-nested-payload");

        let empty_sub = Directory::default();
        let d_empty_sub = ctx.server.put_blob(&empty_sub.encode_to_vec());
        let sub_dir = Directory {
            files: vec![FileNode {
                name: "remote_nested.bin".into(),
                digest: Some(d_remote_nested),
                is_executable: false,
                node_properties: None,
            }],
            directories: vec![DirectoryNode {
                name: "empty_sub".into(),
                digest: Some(d_empty_sub),
            }],
            symlinks: vec![],
            node_properties: None,
        };
        let d_sub_dir = ctx.server.put_blob(&sub_dir.encode_to_vec());
        let root_dir = Directory {
            files: vec![
                FileNode {
                    name: "empty.txt".into(),
                    digest: Some(d_empty),
                    is_executable: false,
                    node_properties: None,
                },
                FileNode {
                    name: "matched.log".into(),
                    digest: Some(d_matched),
                    is_executable: false,
                    node_properties: None,
                },
                FileNode {
                    name: "remote_top.bin".into(),
                    digest: Some(d_remote_top),
                    is_executable: false,
                    node_properties: None,
                },
            ],
            directories: vec![DirectoryNode {
                name: "sub".into(),
                digest: Some(d_sub_dir),
            }],
            symlinks: vec![],
            node_properties: None,
        };
        let tree = Tree {
            root: Some(root_dir),
            children: vec![sub_dir, empty_sub],
        };
        let tree_digest = ctx.server.put_blob(&tree.encode_to_vec());
        Ok(ActionResult {
            output_directories: vec![OutputDirectory {
                path,
                tree_digest: Some(tree_digest),
                ..Default::default()
            }],
            ..Default::default()
        })
    });

    let so = StrategyOptions {
        spawn_strategy: vec!["remote".into()],
        ..Default::default()
    };
    let rt = runtime(
        &root,
        &server,
        true,
        &[
            "--remote_download_outputs=minimal",
            "--remote_download_regex=.*\\.log$",
            "--experimental_remote_cache_ttl=3h",
        ],
        so,
        DynamicOptions::default(),
    );

    let owner = Label::parse_canonical("//t:tree").unwrap();
    let mut tree_art = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("out_tree"),
        owner.clone(),
    );
    tree_art.is_tree_artifact = true;
    let tree_rel = tree_art.exec_path.path_string().to_string();
    let tree_disk = root.join("ob/execroot/_main").join(&tree_rel);

    let action = ActionAnalysisMetadata::SpawnAction {
        execution_platform: None,
        owner: owner.clone(),
        mnemonic: "GenTree".into(),
        progress_message: "Doing GenTree //t:tree".into(),
        argv: vec!["/bin/sh".into(), "-c".into(), "true".into()],
        env: BTreeMap::new().into(),
        inherited_env: Default::default(),
        unset_env: Default::default(),
        inputs: vec![].into(),
        outputs: vec![tree_art.clone()],
        execution_info: BTreeMap::new().into(),
        tools: Vec::new(),
        java_compile: None,
        deferred_command_line: None,
        resource_set: Default::default(),
        execute_unconditionally: false,
        owner_is_tool: false,
        unused_inputs_list: None,
    };

    // Downstream consumer action taking `tree_art` as input, to verify `md_digest_with` too.
    let consumer_out = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("consumer_done.txt"),
        owner.clone(),
    );
    let consumer = ActionAnalysisMetadata::SpawnAction {
        execution_platform: None,
        owner,
        mnemonic: "ConsumeTree".into(),
        progress_message: "Doing ConsumeTree //t:tree".into(),
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("echo ok > {}", consumer_out.exec_path),
        ],
        env: BTreeMap::new().into(),
        inherited_env: Default::default(),
        unset_env: Default::default(),
        inputs: vec![tree_art.clone()].into(),
        outputs: vec![consumer_out],
        execution_info: BTreeMap::new().into(),
        tools: Vec::new(),
        java_compile: None,
        deferred_command_line: None,
        resource_set: Default::default(),
        execute_unconditionally: false,
        owner_is_tool: false,
        unused_inputs_list: None,
    };

    let fs = LocalFileSystem::default();
    let er = execroot(&root);
    let ac = CompactPersistentActionCache::new();
    let exec_opts = ExecOptions {
        runtime: Some(rt.clone()),
        ..Default::default()
    };

    // 1. Initial execution: hybrid state on disk (`empty.txt`, `matched.log`, `sub/empty_sub` on
    //    local disk; `remote_top.bin` and `sub/remote_nested.bin` unmaterialized in `lazy`).
    let run1 = execute_action_with(&action, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();
    assert!(run1.failure.is_none(), "{:?}", run1.failure);
    assert!(!run1.cache_hit);
    assert!(tree_disk.join("empty.txt").exists());
    assert_eq!(
        std::fs::read(tree_disk.join("matched.log")).unwrap(),
        b"matched-log-bytes"
    );
    assert!(tree_disk.join("sub/empty_sub").is_dir());
    assert!(!tree_disk.join("remote_top.bin").exists());
    assert!(!tree_disk.join("sub/remote_nested.bin").exists());
    assert_eq!(rt.remote.as_ref().unwrap().pending_remote_outputs(), 2);

    let args_out = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("expanded_args.txt"),
        tree_art.owner_label.clone(),
    );
    let args_action = ActionAnalysisMetadata::FileWriteAction {
        owner: tree_art.owner_label.clone(),
        output: args_out.clone(),
        content: Vec::new(),
        is_executable: false,
        inputs: vec![tree_art.clone()],
        param_file_spec: Some(zel_analysis::ParamFileWriteSpec {
            args: vec![format!("{}\x01\x01{tree_rel}", zel_analysis::TREE_MARKER)],
            format: zel_analysis::ParamFileFormat::Multiline,
            flag_groups: Vec::new(),
            flags_only: false,
            deferred: None,
        }),
    };
    let expanded =
        execute_action_with(&args_action, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();
    assert!(expanded.failure.is_none(), "{:?}", expanded.failure);
    let expanded = std::fs::read_to_string(
        root.join("ob/execroot/_main")
            .join(args_out.exec_path.path_string()),
    )
    .unwrap();
    assert_eq!(
        expanded,
        format!(
            "{tree_rel}/empty.txt\n{tree_rel}/matched.log\n{tree_rel}/remote_top.bin\n{tree_rel}/sub/remote_nested.bin\n"
        )
    );
    assert!(!tree_disk.join("remote_top.bin").exists());
    assert!(!tree_disk.join("sub/remote_nested.bin").exists());

    let remote_out = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("args_consumer.txt"),
        tree_art.owner_label.clone(),
    );
    let mut remote_args_action = zel_analysis::Action::new(
        tree_art.owner_label.clone(),
        "ConsumeExpandedTree",
        zel_analysis::ActionKind::Spawn {
            executable: "/bin/tool".into(),
            arguments: vec![zel_analysis::CommandLineArgs {
                args: vec![format!("{}\x01\x01{tree_rel}", zel_analysis::TREE_MARKER)],
                param_file: Some(Box::new(zel_analysis::ParamFileInfo {
                    use_always: true,
                    format: zel_analysis::ParamFileFormat::Multiline,
                    ..Default::default()
                })),
                deferred: None,
            }],
            shell_command: None,
        },
    );
    remote_args_action.inputs.push(tree_art.clone());
    remote_args_action.outputs.push(remote_out);
    let remote_args_action = remote_args_action.lower().remove(0);
    let remote_args_result = execute_action_with(
        &remote_args_action,
        &er,
        &fs,
        &ac,
        &Reporter::new(),
        &exec_opts,
    )
    .unwrap();
    assert!(
        remote_args_result.failure.is_none(),
        "{:?}",
        remote_args_result.failure
    );
    assert!(!tree_disk.join("remote_top.bin").exists());
    assert!(!tree_disk.join("sub/remote_nested.bin").exists());

    let recorded_hybrid_digest = ac.get_entry(&tree_rel).unwrap().files[&tree_rel].clone();
    assert!(!recorded_hybrid_digest.is_empty());

    let c1 = execute_action_with(&consumer, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();
    assert!(c1.failure.is_none(), "{:?}", c1.failure);
    assert!(!c1.cache_hit);
    // `consumer` ran remotely, so `out_tree`'s 2 remote files + `consumer_done.txt` are lazy.
    assert!(!tree_disk.join("remote_top.bin").exists());
    assert!(!tree_disk.join("sub/remote_nested.bin").exists());

    // 2. Unchanged hybrid tree hits the local action cache for both producer and consumer.
    let run2 = execute_action_with(&action, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();
    assert!(run2.cache_hit, "unchanged hybrid tree must be UpToDate");
    let c2 = execute_action_with(&consumer, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();
    assert!(
        c2.cache_hit,
        "unchanged hybrid input tree must keep consumer UpToDate"
    );

    // 3. Modifying a locally materialized child (`matched.log`) invalidates both the consumer's
    //    `md_digest` and the producer's output digest check, triggering re-execution.
    std::fs::write(tree_disk.join("matched.log"), b"tampered-local-bytes").unwrap();
    let c_tampered =
        execute_action_with(&consumer, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();
    assert!(
        !c_tampered.cache_hit,
        "modifying a local child of a hybrid input tree must invalidate consumer md_digest"
    );
    let run3 = execute_action_with(&action, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();
    assert!(
        !run3.cache_hit,
        "modifying a local child of a hybrid tree must invalidate mustExecute"
    );
    assert_eq!(
        std::fs::read(tree_disk.join("matched.log")).unwrap(),
        b"matched-log-bytes"
    );

    // 4. Deleting a locally materialized size-0 child (`empty.txt`) also invalidates the cache.
    std::fs::remove_file(tree_disk.join("empty.txt")).unwrap();
    let run4 = execute_action_with(&action, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();
    assert!(
        !run4.cache_hit,
        "deleting a local size-0 child of a hybrid tree must invalidate mustExecute"
    );
    assert!(tree_disk.join("empty.txt").exists());
    // Refresh `consumer`'s cache entry against the restored hybrid tree before materialization.
    let _ = execute_action_with(&consumer, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();

    // 5. Materialize all remaining remote children of `out_tree` to disk: `path_digest` on the
    //    fully materialized directory must match `recorded_hybrid_digest` byte-for-byte, and both
    //    the producer and consumer actions must remain `UpToDate` without re-executing!
    let dl = rt
        .remote
        .as_ref()
        .unwrap()
        .materialize(
            std::slice::from_ref(&tree_rel),
            &root.join("ob/execroot/_main"),
        )
        .unwrap();
    assert_eq!(dl, 2);
    assert!(rt
        .remote
        .as_ref()
        .unwrap()
        .remote_tree_entries(&tree_rel)
        .is_empty());
    assert_eq!(
        std::fs::read(tree_disk.join("remote_top.bin")).unwrap(),
        b"remote-top-payload"
    );
    assert_eq!(
        std::fs::read(tree_disk.join("sub/remote_nested.bin")).unwrap(),
        b"remote-nested-payload"
    );

    let full_disk_digest = path_digest(
        DigestFunction::default(),
        &fs,
        &er.get_relative(&tree_art.exec_path),
    )
    .expect("materialized tree path_digest");
    assert_eq!(
        full_disk_digest, recorded_hybrid_digest,
        "hybrid tree digest must match fully materialized path_digest"
    );

    let run5 = execute_action_with(&action, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();
    assert!(
        run5.cache_hit,
        "materializing remaining lazy children must keep producer action cache valid"
    );
    let c3 = execute_action_with(&consumer, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();
    assert!(
        c3.cache_hit,
        "materializing remaining lazy children must keep downstream consumer md_digest valid"
    );
}

#[test]
fn tree_symlink_to_external_lazy_artifact_stays_consistent_across_partial_and_full_materialization()
{
    use zel_analysis::{ActionAnalysisMetadata, Artifact};
    use zel_cmdline::Label;
    use zel_exec::action_cache::CompactPersistentActionCache;
    use zel_exec::digest::DigestFunction;
    use zel_exec::{execute_action_with, path_digest, ExecOptions};
    use zel_proto::reapi::{Directory, FileNode, Message, OutputDirectory, SymlinkNode, Tree};

    let root = tmp("tree_ext_symlink");
    let server = FakeReapiServer::new();

    server.set_executor(move |ctx| {
        let path = ctx
            .command
            .output_paths
            .first()
            .or(ctx.command.output_directories.first())
            .or(ctx.command.output_files.first())
            .expect("declared output")
            .clone();
        if path.ends_with("ext_target.bin") {
            let d = ctx.server.put_blob(b"external-lazy-file-bytes");
            return Ok(ActionResult {
                output_files: vec![OutputFile {
                    path,
                    digest: Some(d),
                    ..Default::default()
                }],
                ..Default::default()
            });
        }
        if path.ends_with("ext_tree") {
            let d_ext_child = ctx.server.put_blob(b"external-lazy-tree-child");
            let root_dir = Directory {
                files: vec![FileNode {
                    name: "ext_child.bin".into(),
                    digest: Some(d_ext_child),
                    is_executable: false,
                    node_properties: None,
                }],
                directories: vec![],
                symlinks: vec![],
                node_properties: None,
            };
            let tree = Tree {
                root: Some(root_dir),
                children: vec![],
            };
            let td = ctx.server.put_blob(&tree.encode_to_vec());
            return Ok(ActionResult {
                output_directories: vec![OutputDirectory {
                    path,
                    tree_digest: Some(td),
                    ..Default::default()
                }],
                ..Default::default()
            });
        }
        // `my_tree` has its own lazy file `own_lazy.bin` plus relative symlinks to sibling
        // unmaterialized artifacts `../ext_target.bin` and `../ext_tree`.
        let d_own = ctx.server.put_blob(b"own-lazy-bytes");
        let root_dir = Directory {
            files: vec![FileNode {
                name: "own_lazy.bin".into(),
                digest: Some(d_own),
                is_executable: false,
                node_properties: None,
            }],
            directories: vec![],
            symlinks: vec![
                SymlinkNode {
                    name: "link_dir".into(),
                    target: "../ext_tree".into(),
                    node_properties: None,
                },
                SymlinkNode {
                    name: "link_file".into(),
                    target: "../ext_target.bin".into(),
                    node_properties: None,
                },
            ],
            node_properties: None,
        };
        let tree = Tree {
            root: Some(root_dir),
            children: vec![],
        };
        let td = ctx.server.put_blob(&tree.encode_to_vec());
        Ok(ActionResult {
            output_directories: vec![OutputDirectory {
                path,
                tree_digest: Some(td),
                ..Default::default()
            }],
            ..Default::default()
        })
    });

    let so = StrategyOptions {
        spawn_strategy: vec!["remote".into()],
        ..Default::default()
    };
    let rt = runtime(
        &root,
        &server,
        true,
        &[
            "--remote_download_outputs=minimal",
            "--experimental_remote_cache_ttl=3h",
        ],
        so,
        DynamicOptions::default(),
    );

    let owner = Label::parse_canonical("//t:ext_sym").unwrap();
    let ext_file = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("ext_target.bin"),
        owner.clone(),
    );
    let mut ext_tree = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("ext_tree"),
        owner.clone(),
    );
    ext_tree.is_tree_artifact = true;
    let mut my_tree = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("my_tree"),
        owner.clone(),
    );
    my_tree.is_tree_artifact = true;

    let act_ext_file = ActionAnalysisMetadata::SpawnAction {
        execution_platform: None,
        owner: owner.clone(),
        mnemonic: "GenExtFile".into(),
        progress_message: "Doing GenExtFile //t:ext_sym".into(),
        argv: vec!["/bin/sh".into(), "-c".into(), "true".into()],
        env: BTreeMap::new().into(),
        inherited_env: Default::default(),
        unset_env: Default::default(),
        inputs: vec![].into(),
        outputs: vec![ext_file.clone()],
        execution_info: BTreeMap::new().into(),
        tools: Vec::new(),
        java_compile: None,
        deferred_command_line: None,
        resource_set: Default::default(),
        execute_unconditionally: false,
        owner_is_tool: false,
        unused_inputs_list: None,
    };
    let act_ext_tree = ActionAnalysisMetadata::SpawnAction {
        execution_platform: None,
        owner: owner.clone(),
        mnemonic: "GenExtTree".into(),
        progress_message: "Doing GenExtTree //t:ext_sym".into(),
        argv: vec!["/bin/sh".into(), "-c".into(), "true".into()],
        env: BTreeMap::new().into(),
        inherited_env: Default::default(),
        unset_env: Default::default(),
        inputs: vec![].into(),
        outputs: vec![ext_tree.clone()],
        execution_info: BTreeMap::new().into(),
        tools: Vec::new(),
        java_compile: None,
        deferred_command_line: None,
        resource_set: Default::default(),
        execute_unconditionally: false,
        owner_is_tool: false,
        unused_inputs_list: None,
    };
    let act_my_tree = ActionAnalysisMetadata::SpawnAction {
        execution_platform: None,
        owner,
        mnemonic: "GenMyTree".into(),
        progress_message: "Doing GenMyTree //t:ext_sym".into(),
        argv: vec!["/bin/sh".into(), "-c".into(), "true".into()],
        env: BTreeMap::new().into(),
        inherited_env: Default::default(),
        unset_env: Default::default(),
        inputs: vec![ext_file.clone(), ext_tree.clone()].into(),
        outputs: vec![my_tree.clone()],
        execution_info: BTreeMap::new().into(),
        tools: Vec::new(),
        java_compile: None,
        deferred_command_line: None,
        resource_set: Default::default(),
        execute_unconditionally: false,
        owner_is_tool: false,
        unused_inputs_list: None,
    };

    let fs = LocalFileSystem::default();
    let er = execroot(&root);
    let er_disk = root.join("ob/execroot/_main");
    let ac = CompactPersistentActionCache::new();
    let exec_opts = ExecOptions {
        runtime: Some(rt.clone()),
        ..Default::default()
    };

    // 1. Produce `ext_target.bin`, `ext_tree`, and `my_tree` in minimal mode (all blobs stay lazy).
    assert!(
        execute_action_with(&act_ext_file, &er, &fs, &ac, &Reporter::new(), &exec_opts)
            .unwrap()
            .failure
            .is_none()
    );
    assert!(
        execute_action_with(&act_ext_tree, &er, &fs, &ac, &Reporter::new(), &exec_opts)
            .unwrap()
            .failure
            .is_none()
    );
    let r1 =
        execute_action_with(&act_my_tree, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();
    assert!(r1.failure.is_none(), "{:?}", r1.failure);
    assert!(!r1.cache_hit);

    let my_tree_rel = my_tree.exec_path.path_string().to_string();
    let ext_file_rel = ext_file.exec_path.path_string().to_string();
    let ext_tree_rel = ext_tree.exec_path.path_string().to_string();
    let recorded_digest = ac.get_entry(&my_tree_rel).unwrap().files[&my_tree_rel].clone();
    assert!(!recorded_digest.is_empty());

    // 2. Materialize ONLY `my_tree`: `my_tree/own_lazy.bin` is now on disk so `my_tree` has zero
    //    `lazy` entries of its own, while `ext_target.bin` and `ext_tree/ext_child.bin` remain
    //    unmaterialized (`my_tree/link_file` still dangles on local disk).
    let dl_my = rt
        .remote
        .as_ref()
        .unwrap()
        .materialize(std::slice::from_ref(&my_tree_rel), &er_disk)
        .unwrap();
    assert_eq!(dl_my, 1);
    assert!(rt
        .remote
        .as_ref()
        .unwrap()
        .remote_tree_entries(&my_tree_rel)
        .is_empty());
    assert!(!er_disk.join(&ext_file_rel).exists());
    assert!(!er_disk.join(&ext_tree_rel).join("ext_child.bin").exists());

    let r2 =
        execute_action_with(&act_my_tree, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();
    assert!(
        r2.cache_hit,
        "materializing `my_tree` while external symlink targets remain lazy must not dirty `my_tree`"
    );

    // 3. Now materialize `ext_target.bin` and `ext_tree` too: all symlinks resolve on local disk,
    //    `pending_remote_outputs() == 0`, `path_digest` must equal `recorded_digest`, and the
    //    action cache must remain `UpToDate`.
    let dl_ext = rt
        .remote
        .as_ref()
        .unwrap()
        .materialize(&[ext_file_rel, ext_tree_rel], &er_disk)
        .unwrap();
    assert_eq!(dl_ext, 2);
    assert_eq!(rt.remote.as_ref().unwrap().pending_remote_outputs(), 0);

    let full_disk_digest = path_digest(
        DigestFunction::default(),
        &fs,
        &er.get_relative(&my_tree.exec_path),
    )
    .expect("fully materialized path_digest");
    assert_eq!(
        full_disk_digest, recorded_digest,
        "fully materialized `path_digest` must match initial hybrid digest"
    );

    let r3 =
        execute_action_with(&act_my_tree, &er, &fs, &ac, &Reporter::new(), &exec_opts).unwrap();
    assert!(
        r3.cache_hit,
        "action cache must remain UpToDate once external symlink targets are materialized"
    );
}

#[test]
fn remote_strategy_forwards_stream_out_hook_across_exec_cache_hit_and_local_fallback() {
    let root = tmp("remote-stream-hook");
    let server = FakeReapiServer::new();
    server.set_executor(|ctx| {
        if ctx
            .command
            .arguments
            .iter()
            .any(|a| a.contains("FALLBACK_ME"))
        {
            return Err(zel_remote::grpc::GrpcStatus::new(14, "transient outage"));
        }
        let out = ctx.server.put_blob(b"payload");
        Ok(ActionResult {
            output_files: vec![OutputFile {
                path: "out/r.txt".into(),
                digest: Some(out),
                ..Default::default()
            }],
            stdout_raw: b"from-remote\n".to_vec(),
            ..Default::default()
        })
    });
    let so = StrategyOptions {
        spawn_strategy: vec!["remote".into()],
        remote_local_fallback_strategy: "standalone".into(),
        ..Default::default()
    };
    let rt = runtime(
        &root,
        &server,
        true,
        &[
            "--remote_download_outputs=all",
            "--remote_local_fallback=true",
        ],
        so,
        DynamicOptions::default(),
    );

    let capture = |sp: &Spawn| -> (zel_sandbox::SpawnResult, String) {
        let buf = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let buf_cb = buf.clone();
        let hooks = zel_sandbox::ExecHooks {
            stream_out: Some(Arc::new(move |chunk: &[u8]| {
                buf_cb.lock().unwrap().extend_from_slice(chunk);
            })),
            ..Default::default()
        };
        let res = rt
            .execute_with_hooks(
                sp,
                "Testing //t:t",
                &execroot(&root),
                &LocalFileSystem::default(),
                &Reporter::new(),
                &hooks,
            )
            .unwrap()
            .unwrap();
        let s = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
        (res, s)
    };

    // 1. Remote execution forwards `stdout` to `stream_out`.
    let sp_remote = spawn("echo local > out/r.txt", &[], &["out/r.txt"], &[]);
    let (r1, s1) = capture(&sp_remote);
    assert_eq!(r1.runner_name, "remote");
    assert_eq!(s1, "from-remote\n");

    // 2. Subsequent remote cache hit also forwards cached `stdout` to `stream_out`.
    let (r2, s2) = capture(&sp_remote);
    assert_eq!(r2.runner_name, "remote cache hit");
    assert_eq!(s2, "from-remote\n");

    // 3. Transient remote outage under `--spawn_strategy=remote --remote_local_fallback=true`
    //    falls back to `LocalKindRunner` and forwards live `stream_out` from local execution.
    let sp_fallback = spawn(
        "echo FALLBACK_ME && mkdir -p out && echo ok > out/s.txt",
        &[],
        &["out/s.txt"],
        &[],
    );
    let (r3, s3) = capture(&sp_fallback);
    assert_eq!(r3.status, SpawnStatus::Success);
    assert_eq!(s3, "FALLBACK_ME\n");
}

/// `SpawnIncludeScanner`: with a remote executor, `grep-includes` runs as a `GrepIncludes` spawn
/// on the executor, and the include set it reports prunes the compile action's inputs.
#[test]
fn include_extraction_runs_as_a_remote_spawn_and_prunes_compile_inputs() {
    use std::sync::Mutex;
    use zel_analysis::{ActionAnalysisMetadata, Artifact};
    use zel_cmdline::Label;
    use zel_exec::action_cache::CompactPersistentActionCache;
    use zel_exec::{execute_action_with, ExecOptions};
    use zel_proto::reapi::{Directory, Message};

    let root = tmp("remote_grep_includes");
    let er_path = root.join("ob/execroot/_main");
    for (name, content) in [
        ("grep-includes", "tool"),
        ("src.cc", "#include \"used.h\"\n"),
        ("used.h", "// used\n"),
        ("unused.h", "// unused\n"),
    ] {
        std::fs::write(er_path.join(name), content).unwrap();
    }

    let server = FakeReapiServer::new();
    let grep_commands: Arc<Mutex<Vec<Vec<String>>>> = Default::default();
    let compile_inputs: Arc<Mutex<Vec<Vec<String>>>> = Default::default();
    {
        let grep_commands = grep_commands.clone();
        let compile_inputs = compile_inputs.clone();
        server.set_executor(move |ctx| {
            let (path, content) =
                if ctx.command.arguments.first().map(String::as_str) == Some("grep-includes") {
                    grep_commands
                        .lock()
                        .unwrap()
                        .push(ctx.command.arguments.clone());
                    // What `grep-includes` prints for `src.cc`: the kind character, then the path.
                    (ctx.command.arguments[2].clone(), "\"used.h\n".to_string())
                } else {
                    let bytes = ctx
                        .server
                        .get_blob(ctx.action.input_root_digest.as_ref().unwrap())
                        .unwrap();
                    let directory = Directory::decode(bytes.as_slice()).unwrap();
                    compile_inputs
                        .lock()
                        .unwrap()
                        .push(directory.files.iter().map(|f| f.name.clone()).collect());
                    (
                        ctx.command
                            .output_paths
                            .first()
                            .or(ctx.command.output_files.first())
                            .expect("declared output")
                            .clone(),
                        "object".to_string(),
                    )
                };
            let digest = ctx.server.put_blob(content.as_bytes());
            Ok(ActionResult {
                output_files: vec![OutputFile {
                    path,
                    digest: Some(digest),
                    ..Default::default()
                }],
                ..Default::default()
            })
        });
    }
    let rt = runtime(
        &root,
        &server,
        true,
        &[],
        StrategyOptions {
            spawn_strategy: vec!["remote".into()],
            ..Default::default()
        },
        DynamicOptions::default(),
    );

    let owner = Label::parse_canonical("//t:t").unwrap();
    let source = |name: &str| Artifact::source(PathFragment::create(name), owner.clone());
    let object = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("out/a.o"),
        owner.clone(),
    );
    let tool = source("grep-includes");
    let action = ActionAnalysisMetadata::SpawnAction {
        execution_platform: None,
        owner: owner.clone(),
        mnemonic: "CppCompile".into(),
        progress_message: "Compiling src.cc".into(),
        argv: vec![
            "cc".into(),
            "-I.".into(),
            "-c".into(),
            "src.cc".into(),
            "-o".into(),
            object.exec_path.to_string(),
        ],
        env: BTreeMap::new().into(),
        inherited_env: Default::default(),
        unset_env: Default::default(),
        inputs: vec![
            tool.clone(),
            source("src.cc"),
            source("used.h"),
            source("unused.h"),
        ]
        .into(),
        outputs: vec![object],
        execution_info: BTreeMap::from([
            ("zel-include-scanning".to_string(), String::new()),
            (
                "zel-include-extraction-threshold".to_string(),
                "0".to_string(),
            ),
            ("zel-grep-includes".to_string(), "grep-includes".to_string()),
        ])
        .into(),
        tools: vec![tool],
        java_compile: None,
        deferred_command_line: None,
        resource_set: Default::default(),
        execute_unconditionally: false,
        owner_is_tool: false,
        unused_inputs_list: None,
    };

    let fs = LocalFileSystem::default();
    let outcome = execute_action_with(
        &action,
        &execroot(&root),
        &fs,
        &CompactPersistentActionCache::new(),
        &Reporter::new(),
        &ExecOptions {
            runtime: Some(rt),
            ..Default::default()
        },
    )
    .expect("execute_action_with");
    assert!(
        outcome.failure.is_none(),
        "unexpected failure: {:?}",
        outcome.failure
    );

    // Threshold 0 extracts every scanned file remotely: the source and the header it reaches.
    let greps = grep_commands.lock().unwrap();
    let mut inputs: Vec<&str> = greps.iter().map(|command| command[1].as_str()).collect();
    inputs.sort_unstable();
    assert_eq!(inputs, ["src.cc", "used.h"], "{greps:?}");
    assert!(greps
        .iter()
        .all(|command| command[0] == "grep-includes" && command[3] == "c++"));
    let compiles = compile_inputs.lock().unwrap();
    assert_eq!(compiles.len(), 1, "one remote compile: {compiles:?}");
    assert!(compiles[0].contains(&"used.h".to_string()), "{compiles:?}");
    assert!(
        !compiles[0].contains(&"unused.h".to_string()),
        "unreferenced header must be pruned: {compiles:?}"
    );
}
