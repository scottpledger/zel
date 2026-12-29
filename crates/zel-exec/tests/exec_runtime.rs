//! Integration tests of the execution runtime: strategy selection → runners, sandboxing, action
//! cache semantics (action key, discovered inputs, digest functions), `--check_up_to_date` and
//! resource limits.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::sync::Arc;
use zel_analysis::{Action, ActionAnalysisMetadata, ActionKind, Artifact, CommandLineArgs};
use zel_cmdline::Label;
use zel_events::Reporter;
use zel_exec::resources::ResourceManager;
use zel_exec::strategy::{SpawnStrategyRegistry, StrategyAvailability, StrategyOptions};
use zel_exec::*;
use zel_sandbox::sandbox::{SandboxKind, SandboxOptions, SandboxRunner};
use zel_vfs::{LocalFileSystem, PathFragment};

struct Ws {
    execroot: PathFragment,
    root: std::path::PathBuf,
}

fn ws(name: &str) -> Ws {
    let d = std::env::temp_dir().join(format!("zel-rt-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let er = d.join("ob/execroot/_main");
    std::fs::create_dir_all(&er).unwrap();
    let root = std::fs::canonicalize(&d).unwrap();
    let er = root.join("ob/execroot/_main");
    Ws {
        execroot: PathFragment::create(er.to_str().unwrap()),
        root,
    }
}

fn out(rel: &str) -> Artifact {
    Artifact::derived(
        "k8-fastbuild",
        PathFragment::create(rel.trim_start_matches("bazel-out/k8-fastbuild/bin/")),
        Label::parse_canonical("//pkg:t").unwrap(),
    )
}

fn src(rel: &str) -> Artifact {
    Artifact::source(
        PathFragment::create(rel),
        Label::parse_canonical("//pkg:t").unwrap(),
    )
}

fn spawn(
    mnemonic: &str,
    script: &str,
    inputs: Vec<Artifact>,
    outputs: Vec<Artifact>,
    info: &[(&str, &str)],
) -> ActionAnalysisMetadata {
    ActionAnalysisMetadata::SpawnAction {
        execution_platform: None,
        owner: Label::parse_canonical("//pkg:t").unwrap(),
        mnemonic: mnemonic.into(),
        progress_message: format!("Doing {mnemonic} //pkg:t"),
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        env: BTreeMap::new().into(),
        inherited_env: Default::default(),
        unset_env: Default::default(),
        inputs: inputs.into(),
        outputs,
        execution_info: info
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        tools: Vec::new(),
        unused_inputs_list: None,
        java_compile: None,
        deferred_command_line: None,
        resource_set: Default::default(),
        execute_unconditionally: false,
        owner_is_tool: false,
    }
}

fn runtime(w: &Ws, opts: StrategyOptions, cpu: f64) -> Arc<ExecRuntime> {
    let av = StrategyAvailability {
        process_wrapper_sandbox: true,
        ..Default::default()
    };
    let registry = SpawnStrategyRegistry::build(&opts, &av).unwrap();
    let er = std::path::Path::new(w.execroot.path_string());
    let sandbox_base = w.root.join("ob/sandbox");
    let runner = SandboxRunner::new(
        SandboxKind::ProcessWrapper,
        er,
        &sandbox_base,
        SandboxOptions::default(),
        BTreeMap::new(),
        None,
    );
    Arc::new(ExecRuntime {
        registry,
        sandbox_runners: vec![runner],
        worker: None,
        resources: ResourceManager::new(cpu, 1e9, BTreeMap::new(), 0),
        sandbox_debug: false,
        kill_delay: None,
        remote: None,
        dynamic: Default::default(),
        delay_local: Default::default(),
        allowed_local_actions_regex: None,
        remote_setup_error: None,
    })
}

fn run(
    a: &ActionAnalysisMetadata,
    w: &Ws,
    cache: &CompactPersistentActionCache,
    opts: &ExecOptions,
) -> ActionExecutionOutcome {
    execute_action_with(
        a,
        &w.execroot,
        &LocalFileSystem::default(),
        cache,
        &Reporter::new(),
        opts,
    )
    .unwrap()
}

#[test]
fn deferred_spawn_reports_missing_tree_for_rewinding() {
    let w = ws("args-missing-tree");
    let mut tree = out("bazel-out/k8-fastbuild/bin/pkg/tree");
    tree.is_tree_artifact = true;
    let mut action = Action::new(
        Label::parse_canonical("//pkg:t").unwrap(),
        "TreeConsumer",
        ActionKind::Spawn {
            executable: "/bin/echo".into(),
            arguments: vec![CommandLineArgs {
                args: vec![format!(
                    "{}\u{1}\u{1}{}",
                    zel_analysis::args::TREE_MARKER,
                    tree.exec_path
                )],
                param_file: None,
                deferred: None,
            }],
            shell_command: None,
        },
    );
    action.inputs.push(tree.clone());
    action
        .outputs
        .push(out("bazel-out/k8-fastbuild/bin/pkg/out"));
    let action = action.lower().remove(0);
    let cache = CompactPersistentActionCache::new();
    for rewind in [false, true] {
        let opts = ExecOptions {
            rewind_lost_inputs: rewind,
            ..Default::default()
        };
        let result = run(&action, &w, &cache, &opts);
        let failure = result.failure.expect("missing tree must fail");
        assert!(failure.messages.iter().any(|m| m.contains("lost inputs")));
        if rewind {
            assert_eq!(failure.lost_inputs, [tree.exec_path.path_string()]);
        } else {
            assert!(failure.lost_inputs.is_empty());
        }
    }
}

#[test]
fn strategies_select_the_runner() {
    let w = ws("strat");
    let o = out("bazel-out/k8-fastbuild/bin/pkg/a");
    let a = spawn(
        "Genrule",
        "echo a > bazel-out/k8-fastbuild/bin/pkg/a",
        vec![],
        vec![o],
        &[],
    );
    let cache = CompactPersistentActionCache::new();
    // Default: worker (unsupported by the spawn) → sandboxed (processwrapper-sandbox).
    let opts = ExecOptions {
        runtime: Some(runtime(&w, StrategyOptions::default(), 4.0)),
        ..Default::default()
    };
    let r = run(&a, &w, &cache, &opts);
    assert!(r.succeeded(), "{:?}", r.failure);
    assert_eq!(r.runner.as_deref(), Some("processwrapper-sandbox"));

    // --strategy=Genrule=local routes to the standalone runner.
    let so = StrategyOptions::from_raw(&[], &[], &["Genrule=local".into()], &[]).unwrap();
    let opts = ExecOptions {
        runtime: Some(runtime(&w, so, 4.0)),
        ..Default::default()
    };
    let o2 = out("bazel-out/k8-fastbuild/bin/pkg/b");
    let b = spawn(
        "Genrule",
        "echo b > bazel-out/k8-fastbuild/bin/pkg/b",
        vec![],
        vec![o2],
        &[],
    );
    let r = run(&b, &w, &cache, &opts);
    assert_eq!(r.runner.as_deref(), Some("local"));

    // Execution requirement `local` skips sandboxing even under the default strategy list.
    let opts = ExecOptions {
        runtime: Some(runtime(&w, StrategyOptions::default(), 4.0)),
        ..Default::default()
    };
    let o3 = out("bazel-out/k8-fastbuild/bin/pkg/c");
    let c = spawn(
        "Genrule",
        "echo c > bazel-out/k8-fastbuild/bin/pkg/c",
        vec![],
        vec![o3],
        &[("local", "1")],
    );
    assert_eq!(run(&c, &w, &cache, &opts).runner.as_deref(), Some("local"));
}

#[test]
fn no_usable_strategy_is_a_failure_with_resolver_message() {
    let w = ws("nousable");
    let so = StrategyOptions {
        spawn_strategy: vec!["worker".into()],
        ..Default::default()
    };
    let opts = ExecOptions {
        runtime: Some(runtime(&w, so, 4.0)),
        ..Default::default()
    };
    let a = spawn(
        "Genrule",
        "true",
        vec![],
        vec![out("bazel-out/k8-fastbuild/bin/pkg/x")],
        &[],
    );
    let r = run(&a, &w, &CompactPersistentActionCache::new(), &opts);
    let f = r.failure.unwrap();
    assert!(f.messages[0].contains("Doing Genrule //pkg:t failed: Genrule spawn cannot be executed with any of the available strategies: [worker]."), "{:?}", f.messages);
}

#[test]
fn sandbox_hides_undeclared_inputs_and_local_does_not() {
    let w = ws("hide");
    std::fs::create_dir_all(w.root.join("ob/execroot/_main/pkg")).unwrap();
    std::fs::write(w.root.join("ob/execroot/_main/pkg/secret.txt"), "s").unwrap();
    std::fs::write(w.root.join("ob/execroot/_main/pkg/in.txt"), "i").unwrap();
    let o = out("bazel-out/k8-fastbuild/bin/pkg/h");
    let script = "cat pkg/in.txt > bazel-out/k8-fastbuild/bin/pkg/h; if [ -e pkg/secret.txt ]; then echo SEES >> bazel-out/k8-fastbuild/bin/pkg/h; fi";
    let a = spawn("Genrule", script, vec![src("pkg/in.txt")], vec![o], &[]);
    let cache = CompactPersistentActionCache::new();
    let opts = ExecOptions {
        runtime: Some(runtime(&w, StrategyOptions::default(), 4.0)),
        ..Default::default()
    };
    assert!(run(&a, &w, &cache, &opts).succeeded());
    assert_eq!(
        std::fs::read_to_string(
            w.root
                .join("ob/execroot/_main/bazel-out/k8-fastbuild/bin/pkg/h")
        )
        .unwrap(),
        "i"
    );
    let so = StrategyOptions::from_raw(&["local".into()], &[], &[], &[]).unwrap();
    let opts = ExecOptions {
        runtime: Some(runtime(&w, so, 4.0)),
        ..Default::default()
    };
    cache.clear();
    assert!(run(&a, &w, &cache, &opts).succeeded());
    assert_eq!(
        std::fs::read_to_string(
            w.root
                .join("ob/execroot/_main/bazel-out/k8-fastbuild/bin/pkg/h")
        )
        .unwrap(),
        "iSEES\n"
    );
}

#[test]
fn action_key_covers_command_env_and_inputs() {
    let w = ws("key");
    std::fs::create_dir_all(w.root.join("ob/execroot/_main/pkg")).unwrap();
    let input = w.root.join("ob/execroot/_main/pkg/in.txt");
    std::fs::write(&input, "one").unwrap();
    let o = out("bazel-out/k8-fastbuild/bin/pkg/k");
    let cache = CompactPersistentActionCache::new();
    let opts = ExecOptions::default();
    let mk = |script: &str| {
        spawn(
            "Genrule",
            script,
            vec![src("pkg/in.txt")],
            vec![o.clone()],
            &[],
        )
    };
    let a = mk("cat pkg/in.txt > bazel-out/k8-fastbuild/bin/pkg/k");
    assert!(!run(&a, &w, &cache, &opts).cache_hit);
    assert!(
        run(&a, &w, &cache, &opts).cache_hit,
        "unchanged action is an action cache hit"
    );
    // Input content change.
    std::fs::write(&input, "two").unwrap();
    assert!(!run(&a, &w, &cache, &opts).cache_hit);
    assert_eq!(
        std::fs::read_to_string(
            w.root
                .join("ob/execroot/_main/bazel-out/k8-fastbuild/bin/pkg/k")
        )
        .unwrap(),
        "two"
    );
    assert!(run(&a, &w, &cache, &opts).cache_hit);
    // Command line change.
    let b = mk("cat pkg/in.txt > bazel-out/k8-fastbuild/bin/pkg/k # changed");
    assert!(!run(&b, &w, &cache, &opts).cache_hit);
    // Execution requirement change.
    let c = spawn(
        "Genrule",
        "cat pkg/in.txt > bazel-out/k8-fastbuild/bin/pkg/k # changed",
        vec![src("pkg/in.txt")],
        vec![o.clone()],
        &[("no-cache", "1")],
    );
    assert!(!run(&c, &w, &cache, &opts).cache_hit);
    // Env change.
    let mut d = c;
    if let ActionAnalysisMetadata::SpawnAction { env, .. } = &mut d {
        env.insert("X".into(), "1".into());
    }
    assert!(!run(&d, &w, &cache, &opts).cache_hit);
}

#[test]
fn discovered_inputs_from_depfile_invalidate_the_action() {
    let w = ws("dotd");
    let er = w.root.join("ob/execroot/_main");
    std::fs::create_dir_all(er.join("pkg")).unwrap();
    std::fs::write(er.join("pkg/a.c"), "int main(){}").unwrap();
    std::fs::write(er.join("pkg/hidden.h"), "v1").unwrap();
    let obj = out("bazel-out/k8-fastbuild/bin/pkg/a.o");
    let dfile = out("bazel-out/k8-fastbuild/bin/pkg/a.d");
    let script = "cp pkg/a.c bazel-out/k8-fastbuild/bin/pkg/a.o; printf 'bazel-out/k8-fastbuild/bin/pkg/a.o: pkg/a.c \\\\\\n pkg/hidden.h\\n' > bazel-out/k8-fastbuild/bin/pkg/a.d";
    let a = spawn(
        "CppCompile",
        script,
        vec![src("pkg/a.c")],
        vec![obj, dfile],
        &[],
    );
    let cache = CompactPersistentActionCache::new();
    let opts = ExecOptions::default();
    assert!(!run(&a, &w, &cache, &opts).cache_hit);
    let e = cache
        .get_entry("bazel-out/k8-fastbuild/bin/pkg/a.o")
        .unwrap();
    assert_eq!(e.discovered_inputs, vec!["pkg/hidden.h"]);
    assert!(run(&a, &w, &cache, &opts).cache_hit);
    // Touching the discovered (undeclared) header re-executes.
    std::fs::write(er.join("pkg/hidden.h"), "v2").unwrap();
    assert!(!run(&a, &w, &cache, &opts).cache_hit);
    assert!(run(&a, &w, &cache, &opts).cache_hit);
}

#[test]
fn depfile_parser() {
    assert_eq!(
        parse_depfile("out.o: a.c \\\n  b.h c\\ d.h\nother.o: x.h\n").unwrap(),
        vec!["a.c", "b.h", "c d.h", "x.h"]
    );
    assert!(parse_depfile("").unwrap().is_empty());
}

#[test]
fn check_up_to_date_never_executes() {
    let w = ws("cuptd");
    let o = out("bazel-out/k8-fastbuild/bin/pkg/u");
    let a = spawn(
        "Genrule",
        "echo u > bazel-out/k8-fastbuild/bin/pkg/u",
        vec![],
        vec![o],
        &[],
    );
    let cache = CompactPersistentActionCache::new();
    let check = ExecOptions {
        check_up_to_date: true,
        ..Default::default()
    };
    let r = run(&a, &w, &cache, &check);
    assert_eq!(
        r.failure.unwrap().messages,
        vec!["ERROR: action 'Doing Genrule //pkg:t' is not up-to-date"]
    );
    assert!(!w
        .root
        .join("ob/execroot/_main/bazel-out/k8-fastbuild/bin/pkg/u")
        .exists());
    // After a real build, the check passes (action cache hit).
    assert!(run(&a, &w, &cache, &ExecOptions::default()).succeeded());
    let r = run(&a, &w, &cache, &check);
    assert!(r.cache_hit && r.succeeded());
}

#[test]
fn resource_manager_limits_parallel_spawns() {
    let w = ws("res");
    // cpu=1 => spawns (1 cpu each) run one at a time even with 4 scheduler threads.
    let rt = runtime(
        &w,
        StrategyOptions::from_raw(&["local".into()], &[], &[], &[]).unwrap(),
        1.0,
    );
    let mk = |n: &str| {
        spawn(
            "Genrule",
            &format!("sleep 0.3; echo x > bazel-out/k8-fastbuild/bin/pkg/{n}"),
            vec![],
            vec![out(&format!("bazel-out/k8-fastbuild/bin/pkg/{n}"))],
            &[],
        )
    };
    let actions = [mk("r1"), mk("r2"), mk("r3")];
    let refs: Vec<&ActionAnalysisMetadata> = actions.iter().collect();
    let opts = ExecOptions {
        runtime: Some(rt),
        ..Default::default()
    };
    let t = std::time::Instant::now();
    let res = execute_actions(
        &refs,
        4,
        false,
        &w.execroot,
        &LocalFileSystem::default(),
        &CompactPersistentActionCache::new(),
        &Reporter::new(),
        &opts,
    );
    assert_eq!(res.failed(), 0);
    assert!(
        t.elapsed().as_millis() >= 880,
        "serialized by the resource manager: {:?}",
        t.elapsed()
    );

    let w2 = ws("res2");
    let rt = runtime(
        &w2,
        StrategyOptions::from_raw(&["local".into()], &[], &[], &[]).unwrap(),
        8.0,
    );
    let opts = ExecOptions {
        runtime: Some(rt),
        ..Default::default()
    };
    let t = std::time::Instant::now();
    let res = execute_actions(
        &refs,
        4,
        false,
        &w2.execroot,
        &LocalFileSystem::default(),
        &CompactPersistentActionCache::new(),
        &Reporter::new(),
        &opts,
    );
    assert_eq!(res.failed(), 0);
    assert!(
        t.elapsed().as_millis() < 800,
        "parallel with enough cpu: {:?}",
        t.elapsed()
    );
}

#[test]
fn digest_function_changes_cache_keys_and_is_honored() {
    let w = ws("dig");
    let o = out("bazel-out/k8-fastbuild/bin/pkg/d");
    let a = spawn(
        "Genrule",
        "echo d > bazel-out/k8-fastbuild/bin/pkg/d",
        vec![],
        vec![o],
        &[],
    );
    for f in DigestFunction::ALL {
        let cache = CompactPersistentActionCache::with_digest(f);
        let opts = ExecOptions {
            digest: f,
            ..Default::default()
        };
        assert!(!run(&a, &w, &cache, &opts).cache_hit);
        let e = cache.get_entry("bazel-out/k8-fastbuild/bin/pkg/d").unwrap();
        assert_eq!(
            e.files["bazel-out/k8-fastbuild/bin/pkg/d"].len(),
            f.digest_length() * 2,
            "{f:?}"
        );
        assert_eq!(e.action_key.len(), f.digest_length() * 2);
        assert!(run(&a, &w, &cache, &opts).cache_hit);
    }
}

#[test]
fn sandbox_failure_message_and_debug_command() {
    let w = ws("dbg");
    let a = spawn(
        "Genrule",
        "echo bad >&2; exit 4",
        vec![],
        vec![out("bazel-out/k8-fastbuild/bin/pkg/f")],
        &[],
    );
    let mut rt = runtime(&w, StrategyOptions::default(), 4.0);
    let r = run(
        &a,
        &w,
        &CompactPersistentActionCache::new(),
        &ExecOptions {
            runtime: Some(rt.clone()),
            ..Default::default()
        },
    );
    let f = r.failure.unwrap();
    assert!(f.messages[0].contains("(Exit 4): sh failed: error executing Genrule command (from genrule rule target //pkg:t) /bin/sh -c"), "{:?}", f.messages);
    assert_eq!(r.runner.as_deref(), Some("processwrapper-sandbox"));
    // With --sandbox_debug the message shows the sandbox command line (cd into the sandbox).
    {
        let er = std::path::Path::new(w.execroot.path_string());
        let runner = SandboxRunner::new(
            SandboxKind::ProcessWrapper,
            er,
            &w.root.join("ob/sandbox"),
            SandboxOptions {
                debug: true,
                ..Default::default()
            },
            BTreeMap::new(),
            None,
        );
        let _r0 = Arc::get_mut(&mut rt);
        let av = StrategyAvailability {
            process_wrapper_sandbox: true,
            ..Default::default()
        };
        let rt2 = Arc::new(ExecRuntime {
            registry: SpawnStrategyRegistry::build(&StrategyOptions::default(), &av).unwrap(),
            sandbox_runners: vec![runner],
            worker: None,
            resources: ResourceManager::new(4.0, 1e9, BTreeMap::new(), 0),
            sandbox_debug: true,
            kill_delay: None,
            remote: None,
            dynamic: Default::default(),
            delay_local: Default::default(),
            allowed_local_actions_regex: None,
            remote_setup_error: None,
        });
        let r = run(
            &a,
            &w,
            &CompactPersistentActionCache::new(),
            &ExecOptions {
                runtime: Some(rt2),
                ..Default::default()
            },
        );
        let m = &r.failure.unwrap().messages[0];
        // The sandbox id is a server-lifetime counter (`SpawnExecutionContext.getId`), so the
        // directory number depends on the spawns run before in this process.
        assert!(
            m.contains("processwrapper-sandbox/") && m.contains("/execroot/_main"),
            "{m}"
        );
        let kept = std::fs::read_dir(w.root.join("ob/sandbox/processwrapper-sandbox"))
            .unwrap()
            .any(|e| e.unwrap().path().join("execroot/_main").exists());
        assert!(kept, "sandbox kept with --sandbox_debug");
    }
}

#[test]
fn symlink_action_links_to_absolute_execroot_path() {
    let w = ws("symlink");
    let er = w.root.join("ob/execroot/_main");
    std::fs::create_dir_all(er.join("pkg")).unwrap();
    std::fs::write(er.join("pkg/run.sh"), "#!/bin/sh\n").unwrap();
    let a = ActionAnalysisMetadata::SymlinkAction {
        owner: Label::parse_canonical("//pkg:sb").unwrap(),
        input_path: PathFragment::create("pkg/run.sh"),
        output: out("bazel-out/k8-fastbuild/bin/pkg/sb"),
        is_executable: false,
        progress_message: None,
        target_type: zel_analysis::SymlinkTargetType::Unspecified,
    };
    let r = run(
        &a,
        &w,
        &CompactPersistentActionCache::new(),
        &ExecOptions::default(),
    );
    assert!(r.succeeded(), "{:?}", r.failure);
    let link = er.join("bazel-out/k8-fastbuild/bin/pkg/sb");
    assert_eq!(std::fs::read_link(&link).unwrap(), er.join("pkg/run.sh"));
    assert!(link.exists());
}

#[test]
fn tree_artifact_outputs_are_precreated_in_every_runner() {
    for (name, strategies) in [
        ("tree-sbx", vec![]),
        ("tree-local", vec!["local".to_string()]),
    ] {
        let w = ws(name);
        let mut d = out("bazel-out/k8-fastbuild/bin/pkg/d");
        d.is_tree_artifact = true;
        // Writes into the directory without mkdir (Bazel creates tree outputs beforehand).
        let a = spawn(
            "Genrule",
            "echo A > bazel-out/k8-fastbuild/bin/pkg/d/a.txt",
            vec![],
            vec![d],
            &[],
        );
        let so = StrategyOptions {
            spawn_strategy: strategies,
            ..Default::default()
        };
        let opts = ExecOptions {
            runtime: Some(runtime(&w, so, 4.0)),
            ..Default::default()
        };
        let r = run(&a, &w, &CompactPersistentActionCache::new(), &opts);
        assert!(r.succeeded(), "{name}: {:?}", r.failure);
        let p = w
            .root
            .join("ob/execroot/_main/bazel-out/k8-fastbuild/bin/pkg/d/a.txt");
        assert_eq!(std::fs::read_to_string(p).unwrap(), "A\n", "{name}");
        // An empty tree is valid too.
        let b = spawn(
            "Genrule",
            "true",
            vec![],
            vec![{
                let mut e = out("bazel-out/k8-fastbuild/bin/pkg/e");
                e.is_tree_artifact = true;
                e
            }],
            &[],
        );
        assert!(
            run(&b, &w, &CompactPersistentActionCache::new(), &opts).succeeded(),
            "{name}"
        );
    }
}

#[test]
fn inherited_env_comes_from_the_client_env_and_is_part_of_the_cache_key() {
    let w = ws("inherit");
    let o = out("bazel-out/k8-fastbuild/bin/pkg/env.txt");
    let mut a = spawn(
        "Genrule",
        "for v in FIXED INH UNS ABSENT; do echo \"$v=${!v-<unset>}\"; done > bazel-out/k8-fastbuild/bin/pkg/env.txt",
        vec![],
        vec![o],
        &[("local", "1")],
    );
    if let ActionAnalysisMetadata::SpawnAction {
        argv,
        env,
        inherited_env,
        unset_env,
        ..
    } = &mut a
    {
        argv[0] = "/bin/bash".into();
        env.insert("FIXED".into(), "f".into());
        env.insert("UNS".into(), "fixed-but-unset".into());
        inherited_env.insert("INH".into());
        inherited_env.insert("ABSENT".into());
        unset_env.insert("UNS".into());
    }
    let client = |inh: Option<&str>| -> BTreeMap<String, String> {
        let mut m: BTreeMap<String, String> = [
            ("UNS".to_string(), "client".to_string()),
            ("IGNORED".to_string(), "x".to_string()),
        ]
        .into();
        if let Some(v) = inh {
            m.insert("INH".into(), v.into());
        }
        m
    };
    let cache = CompactPersistentActionCache::new();
    let read = || {
        std::fs::read_to_string(
            std::path::Path::new(w.execroot.path_string())
                .join("bazel-out/k8-fastbuild/bin/pkg/env.txt"),
        )
        .unwrap()
    };
    let run_with = |c: BTreeMap<String, String>| {
        run(
            &a,
            &w,
            &cache,
            &ExecOptions {
                client_env: c,
                ..Default::default()
            },
        )
    };

    let r = run_with(client(Some("v1")));
    assert!(r.succeeded() && !r.cache_hit, "{:?}", r.failure);
    // Fixed value, inherited value, unset (even though both fixed and in the client env), absent.
    assert_eq!(read(), "FIXED=f\nINH=v1\nUNS=<unset>\nABSENT=<unset>\n");
    // Same inherited value, unrelated variable changed: cache hit.
    let mut c = client(Some("v1"));
    c.insert("IGNORED".into(), "y".into());
    assert!(run_with(c).cache_hit);
    // Different value of an inherited variable: re-executed with the new value.
    let r = run_with(client(Some("v2")));
    assert!(!r.cache_hit);
    assert_eq!(read(), "FIXED=f\nINH=v2\nUNS=<unset>\nABSENT=<unset>\n");
    // Inherited variable disappears from the client environment: re-executed.
    assert!(!run_with(client(None)).cache_hit);
    assert_eq!(
        read(),
        "FIXED=f\nINH=<unset>\nUNS=<unset>\nABSENT=<unset>\n"
    );
    // Changing the set of inherited / unset names changes the action key.
    let mut b = a.clone();
    if let ActionAnalysisMetadata::SpawnAction { inherited_env, .. } = &mut b {
        inherited_env.insert("OTHER".into());
    }
    assert_ne!(a.action_key(), b.action_key());
    assert!(
        !run(
            &b,
            &w,
            &cache,
            &ExecOptions {
                client_env: client(None),
                ..Default::default()
            }
        )
        .cache_hit
    );
}

/// `JavaCompileAction` with `--experimental_java_classpath=bazel`: the first attempt gets the
/// reduced classpath (direct jars + jars named by the direct deps' .jdeps) and
/// `BAZEL_REDUCED`; when the tool reports `requires_reduced_classpath_fallback` in the .jdeps the
/// outputs are deleted and the action re-runs with the full classpath and `BAZEL_FALLBACK`.
#[test]
fn java_compile_reduced_classpath_falls_back_to_the_full_classpath() {
    let w = ws("javared");
    let er = std::path::PathBuf::from(w.execroot.path_string());
    let mk = |rel: &str, body: &[u8]| {
        let p = er.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    mk("pkg/A.java", b"class A {}");
    mk("pkg/a.jar", b"a");
    mk("pkg/b.jar", b"b");
    mk("bazel-out/k8-fastbuild/bin/pkg/a.jdeps", b"");
    let jar = "bazel-out/k8-fastbuild/bin/pkg/x.jar";
    let jdeps = "bazel-out/k8-fastbuild/bin/pkg/x.jdeps";
    let params = format!("{jar}-1.params");
    // Reduced attempt: report the fallback (no jar). Fallback attempt: the "jar" is the
    // classpath param file the tool saw.
    let script = format!(
        "P=${{1#@}}; if grep -q BAZEL_REDUCED \"$P\"; then printf \"\\050\\001\" > {jdeps}; else cp \"$P\" {jar}; : > {jdeps}; fi"
    );
    let spec = |mode: &str| zel_analysis::JavaCompileSpec {
        classpath_mode: mode.into(),
        classpath_arg_index: 1,
        classpath_params_path: params.clone(),
        transitive_inputs: vec!["pkg/a.jar".into(), "pkg/b.jar".into()],
        direct_jars: vec!["pkg/a.jar".into()],
        dependency_artifacts: vec!["bazel-out/k8-fastbuild/bin/pkg/a.jdeps".into()],
        mandatory_inputs: vec!["pkg/A.java".into()],
        deps_proto: jdeps.into(),
    };
    let action = |mode: &str| {
        let mut a = spawn(
            "Javac",
            "",
            vec![
                src("pkg/A.java"),
                src("pkg/a.jar"),
                src("pkg/b.jar"),
                out("bazel-out/k8-fastbuild/bin/pkg/a.jdeps"),
            ],
            vec![out(jar), out(jdeps)],
            &[],
        );
        if let ActionAnalysisMetadata::SpawnAction {
            argv, java_compile, ..
        } = &mut a
        {
            *argv = vec![
                "/bin/sh".into(),
                "-c".into(),
                script.clone(),
                "sh".into(),
                format!("@{params}"),
            ];
            *java_compile = Some(Box::new(spec(mode)));
        }
        a
    };
    let opts = ExecOptions {
        runtime: Some(runtime(&w, StrategyOptions::default(), 4.0)),
        ..Default::default()
    };
    let r = run(
        &action("BAZEL"),
        &w,
        &CompactPersistentActionCache::new(),
        &opts,
    );
    assert!(r.succeeded(), "{:?}", r.failure);
    assert!(er.join(jar).exists(), "the fallback run produced the jar");
    let seen = std::fs::read_to_string(er.join(jar)).unwrap();
    assert_eq!(
        seen,
        "--classpath\npkg/a.jar\npkg/b.jar\n--reduce_classpath_mode\nBAZEL_FALLBACK\n"
    );

    // BAZEL_NO_FALLBACK: a single attempt with the reduced classpath and `--reduce_classpath_mode NONE`.
    let w2 = ws("javared2");
    let er2 = std::path::PathBuf::from(w2.execroot.path_string());
    for (rel, body) in [
        ("pkg/A.java", "class A {}"),
        ("pkg/a.jar", "a"),
        ("pkg/b.jar", "b"),
        ("bazel-out/k8-fastbuild/bin/pkg/a.jdeps", ""),
    ] {
        let p = er2.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    let opts2 = ExecOptions {
        runtime: Some(runtime(&w2, StrategyOptions::default(), 4.0)),
        ..Default::default()
    };
    let r = run(
        &action("BAZEL_NO_FALLBACK"),
        &w2,
        &CompactPersistentActionCache::new(),
        &opts2,
    );
    let seen_nf = std::fs::read_to_string(er2.join(&params)).unwrap();
    assert_eq!(
        seen_nf,
        "--classpath\npkg/a.jar\n--reduce_classpath_mode\nNONE\n"
    );
    assert!(r.succeeded(), "{:?}", r.failure);
    assert_eq!(
        std::fs::read_to_string(er2.join(jar)).unwrap(),
        seen_nf,
        "a single attempt with the reduced classpath"
    );
}

/// Runs a `BAZEL`-mode `JavaCompile` whose tool is `script`; returns the result and the jar path.
fn run_java_compile_script(
    tag: &str,
    script: impl Fn(&str, &str) -> String,
) -> (ActionExecutionOutcome, std::path::PathBuf) {
    let w = ws(tag);
    let er = std::path::PathBuf::from(w.execroot.path_string());
    for (rel, body) in [
        ("pkg/A.java", "class A {}"),
        ("pkg/a.jar", "a"),
        ("pkg/b.jar", "b"),
        ("bazel-out/k8-fastbuild/bin/pkg/a.jdeps", ""),
    ] {
        let p = er.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    let jar = "bazel-out/k8-fastbuild/bin/pkg/x.jar";
    let jdeps = "bazel-out/k8-fastbuild/bin/pkg/x.jdeps";
    let params = format!("{jar}-1.params");
    let mut a = spawn(
        "Javac",
        "",
        vec![
            src("pkg/A.java"),
            src("pkg/a.jar"),
            src("pkg/b.jar"),
            out("bazel-out/k8-fastbuild/bin/pkg/a.jdeps"),
        ],
        vec![out(jar), out(jdeps)],
        &[],
    );
    if let ActionAnalysisMetadata::SpawnAction {
        argv, java_compile, ..
    } = &mut a
    {
        *argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            script(jar, jdeps),
            "sh".into(),
            format!("@{params}"),
        ];
        *java_compile = Some(Box::new(zel_analysis::JavaCompileSpec {
            classpath_mode: "BAZEL".into(),
            classpath_arg_index: 1,
            classpath_params_path: params,
            transitive_inputs: vec!["pkg/a.jar".into(), "pkg/b.jar".into()],
            direct_jars: vec!["pkg/a.jar".into()],
            dependency_artifacts: vec!["bazel-out/k8-fastbuild/bin/pkg/a.jdeps".into()],
            mandatory_inputs: vec!["pkg/A.java".into()],
            deps_proto: jdeps.into(),
        }));
    }
    let opts = ExecOptions {
        runtime: Some(runtime(&w, StrategyOptions::default(), 4.0)),
        ..Default::default()
    };
    let r = run(&a, &w, &CompactPersistentActionCache::new(), &opts);
    (r, er.join(jar))
}

/// Real JavaBuilder exits non-zero when the reduced classpath misses transitive jars, while
/// still writing `requires_reduced_classpath_fallback = true` into the `.jdeps`: the action must
/// retry with the full classpath instead of failing.
#[test]
fn java_compile_reduced_attempt_with_nonzero_exit_still_falls_back() {
    let (r, jar) = run_java_compile_script("javared_nz", |jar, jdeps| {
        format!(
            "P=${{1#@}}; if grep -q BAZEL_REDUCED \"$P\"; then printf \"\\050\\001\" > {jdeps}; exit 1; else cp \"$P\" {jar}; : > {jdeps}; fi"
        )
    });
    assert!(r.succeeded(), "{:?}", r.failure);
    assert_eq!(
        std::fs::read_to_string(jar).unwrap(),
        "--classpath\npkg/a.jar\npkg/b.jar\n--reduce_classpath_mode\nBAZEL_FALLBACK\n"
    );
}

/// A non-zero exit without the fallback marker is a plain compile failure.
#[test]
fn java_compile_nonzero_exit_without_fallback_marker_fails() {
    let (r, _) = run_java_compile_script("javared_nz_plain", |_, jdeps| {
        format!(": > {jdeps}; exit 1")
    });
    assert!(!r.succeeded());
}

/// `JavaCompileAction.readFullOutputDeps`: `.jdeps` with `success = false` fails the action
/// even when the tool exited 0.
#[test]
fn java_compile_jdeps_success_false_fails_the_action() {
    let (r, _) = run_java_compile_script("javared_success_false", |jar, jdeps| {
        format!("printf \"\\030\\000\" > {jdeps}; : > {jar}")
    });
    assert!(!r.succeeded(), "success=false must fail the compile");
    let msg = format!("{:?}", r.failure);
    assert!(
        msg.contains("JavaBuilder reported compilation failure"),
        "{msg}"
    );
}

#[test]
fn strategy_regexp_exemptions_salt_timeout_and_catastrophic_file_write() {
    let w = ws("parity_exec");
    let er = std::path::PathBuf::from(w.execroot.path_string());

    // ExecutorBuilder salt: duplicate calls rejected, salt changes action cache key.
    let mut eb = zel_exec::ExecutorBuilder::new();
    assert_eq!(eb.action_execution_salt(), "");
    eb.set_action_execution_salt("salt-one").unwrap();
    assert!(eb.set_action_execution_salt("salt-two").is_err());

    let cache = CompactPersistentActionCache::new();
    let a = spawn(
        "Genrule",
        "echo salted > bazel-out/k8-fastbuild/bin/pkg/s",
        vec![],
        vec![out("bazel-out/k8-fastbuild/bin/pkg/s")],
        &[],
    );
    let r1 = run(
        &a,
        &w,
        &cache,
        &ExecOptions {
            action_execution_salt: "s1".into(),
            ..Default::default()
        },
    );
    assert!(!r1.cache_hit);
    let r2 = run(
        &a,
        &w,
        &cache,
        &ExecOptions {
            action_execution_salt: "s2".into(),
            ..Default::default()
        },
    );
    assert!(!r2.cache_hit, "different salt must invalidate action cache");

    // Missing input vs literal "<missing>" digest must not collide.
    assert_ne!(
        cache.compute_md_digest(&[("pkg/x".to_string(), None)]),
        cache.compute_md_digest(&[("pkg/x".to_string(), Some("<missing>".to_string()))]),
    );

    // Invalid fractional timeout fails without executing the command.
    let marker = er.join("ran_invalid_timeout");
    let bad_to = spawn(
        "Genrule",
        &format!(
            "touch {} && touch bazel-out/k8-fastbuild/bin/pkg/to",
            marker.display()
        ),
        vec![],
        vec![out("bazel-out/k8-fastbuild/bin/pkg/to")],
        &[("timeout", "1.5")],
    );
    let r_bad = run(&bad_to, &w, &cache, &ExecOptions::default());
    assert!(!r_bad.succeeded());
    assert!(!marker.exists(), "invalid timeout must not execute command");

    // Negative timeout executes and reports Timeout with wall-time sentence.
    let neg_to = spawn(
        "Genrule",
        "touch bazel-out/k8-fastbuild/bin/pkg/neg",
        vec![],
        vec![out("bazel-out/k8-fastbuild/bin/pkg/neg")],
        &[("timeout", "-1")],
    );
    let r_neg = run(&neg_to, &w, &cache, &ExecOptions::default());
    let f_neg = r_neg.failure.unwrap();
    assert!(
        f_neg.messages[0].contains("(Timeout):") && f_neg.messages[0].contains("(timed out after "),
        "{:?}",
        f_neg.messages
    );

    // Verbose failures: Timeout uses the same indented command block and footers as other failures.
    let verbose = ExecOptions {
        verbose_failures: true,
        ..ExecOptions::default()
    };
    let r_vneg = run(&neg_to, &w, &cache, &verbose);
    let m = &r_vneg.failure.unwrap().messages[0];
    assert!(
        m.contains(" \n  (cd ")
            && m.ends_with("\n# Execution platform: @@platforms//host:host")
            && m.contains("(timed out after "),
        "{m}"
    );

    // The footer reports the action's real execution platform.
    let mut plat = spawn(
        "Genrule",
        "exit 3",
        vec![],
        vec![out("bazel-out/k8-fastbuild/bin/pkg/plat")],
        &[],
    );
    if let ActionAnalysisMetadata::SpawnAction {
        execution_platform, ..
    } = &mut plat
    {
        *execution_platform = Some("//plat:linux_x64".into());
    }
    let mut plat_to = spawn(
        "Genrule",
        "touch bazel-out/k8-fastbuild/bin/pkg/plat_to",
        vec![],
        vec![out("bazel-out/k8-fastbuild/bin/pkg/plat_to")],
        &[("timeout", "-1")],
    );
    if let ActionAnalysisMetadata::SpawnAction {
        execution_platform, ..
    } = &mut plat_to
    {
        *execution_platform = Some("//plat:linux_x64".into());
    }
    let r_plat_to = run(&plat_to, &w, &cache, &verbose);
    let m = &r_plat_to.failure.unwrap().messages[0];
    assert!(
        m.ends_with("\n# Execution platform: //plat:linux_x64"),
        "{m}"
    );
    let r_plat = run(&plat, &w, &cache, &verbose);
    let m = &r_plat.failure.unwrap().messages[0];
    assert!(
        m.ends_with("\n# Execution platform: //plat:linux_x64"),
        "{m}"
    );

    // Strategy regexp: TestRunner and None description are exempt; lookahead works.
    let so = StrategyOptions::from_raw(
        &["sandboxed".into()],
        &[],
        &[],
        &["^(?!Skip).*Test.*=local".into()],
    )
    .unwrap();
    let av = StrategyAvailability {
        process_wrapper_sandbox: true,
        ..Default::default()
    };
    let reg = SpawnStrategyRegistry::build(&so, &av).unwrap();
    let mut test_sp = zel_sandbox::Spawn {
        mnemonic: "TestRunner".into(),
        ..Default::default()
    };
    let (strats_tr, _) = reg.resolve_opt(&test_sp, Some("Testing //pkg:t")).unwrap();
    assert_eq!(
        strats_tr[0],
        zel_exec::strategy::StrategyKind::ProcessWrapperSandbox
    );
    test_sp.mnemonic = "Custom".into();
    let (strats_none, _) = reg.resolve_opt(&test_sp, None).unwrap();
    assert_eq!(
        strats_none[0],
        zel_exec::strategy::StrategyKind::ProcessWrapperSandbox
    );
    let (strats_match, _) = reg.resolve_opt(&test_sp, Some("RunTest //pkg:t")).unwrap();
    assert_eq!(
        strats_match[0],
        zel_exec::strategy::StrategyKind::Standalone
    );

    // FileWriteAction follows symlink in place, and directory collision is catastrophic (exit 36),
    // halting independent actions even with keep_going = true.
    let target_file = er.join("real_target.txt");
    std::fs::write(&target_file, b"old").unwrap();
    let sym_out = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("pkg/link_out.txt"),
        Label::parse_canonical("//pkg:fw").unwrap(),
    );
    let sym_abs = er.join(sym_out.exec_path.path_string());
    std::fs::create_dir_all(sym_abs.parent().unwrap()).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target_file, &sym_abs).unwrap();
        let fw = ActionAnalysisMetadata::FileWriteAction {
            owner: Label::parse_canonical("//pkg:fw").unwrap(),
            output: sym_out,
            content: b"new-via-symlink".to_vec(),
            is_executable: false,
            inputs: Vec::new(),
            param_file_spec: None,
        };
        let r_fw = run(&fw, &w, &cache, &ExecOptions::default());
        assert!(r_fw.succeeded(), "{:?}", r_fw.failure);
        assert!(std::fs::symlink_metadata(&sym_abs)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&target_file).unwrap(), b"new-via-symlink");
    }

    // Create a directory at FileWriteAction's output path -> exit 36 + catastrophic stop!
    let bad_fw_art = Artifact::derived(
        "k8-fastbuild",
        PathFragment::create("pkg/dir_collision"),
        Label::parse_canonical("//pkg:badfw").unwrap(),
    );
    std::fs::create_dir_all(er.join(bad_fw_art.exec_path.path_string())).unwrap();
    let bad_fw = ActionAnalysisMetadata::FileWriteAction {
        owner: Label::parse_canonical("//pkg:badfw").unwrap(),
        output: bad_fw_art,
        content: b"boom".to_vec(),
        is_executable: false,
        inputs: Vec::new(),
        param_file_spec: None,
    };
    let after_marker = er.join("ran_after_catastrophic");
    let indep = spawn(
        "Genrule",
        &format!(
            "touch {} && touch bazel-out/k8-fastbuild/bin/pkg/indep",
            after_marker.display()
        ),
        vec![],
        vec![out("bazel-out/k8-fastbuild/bin/pkg/indep")],
        &[],
    );
    let fs = zel_vfs::LocalFileSystem::default();
    let rep = zel_events::Reporter::new();
    let sched = zel_exec::execute_actions(
        &[&bad_fw, &indep],
        1,
        true,
        &w.execroot,
        &fs,
        &cache,
        &rep,
        &ExecOptions::default(),
    );
    let f0 = sched.actions[0]
        .outcome
        .as_ref()
        .unwrap()
        .failure
        .as_ref()
        .unwrap();
    assert_eq!(f0.exit_code, 36);
    assert!(f0.catastrophic);
    assert_eq!(sched.actions[1].state, zel_exec::ActionState::NotRun);
    assert!(!after_marker.exists());

    // StreamedTestOutput: exact 77-dash + '\n' strips header; missing delimiter dumps raw without extra '\n'.
    let stream_dir = er.join("stream_test");
    std::fs::create_dir_all(&stream_dir).unwrap();
    let collected = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let c1 = collected.clone();
    let log1 = stream_dir.join("t1.log");
    std::fs::write(
        &log1,
        b"Executing tests from //pkg:t\n-----------------------------------------------------------------------------\nbody-no-nl",
    )
    .unwrap();
    let st1 = zel_exec::test_runner::StreamedTestOutput::start(
        log1,
        std::sync::Arc::new(move |b| c1.lock().unwrap().extend_from_slice(b)),
    )
    .unwrap();
    st1.close().unwrap();
    assert_eq!(collected.lock().unwrap().as_slice(), b"body-no-nl");

    let collected2 = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let c2 = collected2.clone();
    let log2 = stream_dir.join("t2.log");
    std::fs::write(&log2, b"raw-without-header").unwrap();
    let st2 = zel_exec::test_runner::StreamedTestOutput::start(
        log2,
        std::sync::Arc::new(move |b| c2.lock().unwrap().extend_from_slice(b)),
    )
    .unwrap();
    st2.close().unwrap();
    assert_eq!(collected2.lock().unwrap().as_slice(), b"raw-without-header");
}

#[test]
fn streamed_test_output_emits_live_chunks_before_child_exits_and_posts_progress() {
    use std::os::unix::fs::PermissionsExt;
    use zel_exec::test_runner::{install_test_setup, run_test_in, TestBaseEnv, TestExec, TestSpec};

    let w = ws("live-stream-test");
    let er = std::path::Path::new(w.execroot.path_string());
    let rf = er.join("bin/live.runfiles/_main");
    std::fs::create_dir_all(&rf).unwrap();
    let gate = er.join("release_child.gate");
    let exe = er.join("bin/live");
    let script = format!(
        "#!/bin/sh\necho LIVE_STREAM_LINE\nwhile [ ! -f '{}' ]; do sleep 0.02; done\necho AFTER_GATE_LINE\n",
        gate.display()
    );
    std::fs::write(&exe, script).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let setup = er.join("test-setup.sh");
    install_test_setup(&setup).unwrap();

    let spec = TestSpec {
        label: "//pkg:live".into(),
        exe_runfiles_path: exe.to_string_lossy().into_owned(),
        exe_path: exe,
        runfiles_dir: er.join("bin/live.runfiles"),
        exec_root: er.to_path_buf(),
        workspace_name: "_main".into(),
        test_log_dir: er.join("testlogs/pkg/live"),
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
        base_env: TestBaseEnv {
            action_env: zel_util::action_env::EnvConfig::default().action_environment(false),
            ..Default::default()
        },
        test_filter: None,
        coverage: false,
        coverage_script: None,
        lcov_merger: None,
        coverage_manifest: None,
        zip_undeclared_outputs: false,
        setup_script: setup,
        kill_delay_ms: Some(200),
        test_tmpdir: None,
        check_sharding_support: false,
        test_runner_fail_fast: false,
        unresolved_symlink_inputs: Default::default(),
    };

    let rt = runtime(
        &w,
        StrategyOptions::from_raw(&["local".into()], &[], &[], &[]).unwrap(),
        4.0,
    );
    let rep = Reporter::new();
    let live_buf = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let live_buf_sink = live_buf.clone();

    std::thread::scope(|scope| {
        let test_handle = scope.spawn(|| {
            let te = TestExec {
                runtime: &rt,
                reporter: &rep,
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
                streamed_out: Some(Arc::new(move |chunk: &[u8]| {
                    live_buf_sink.lock().unwrap().extend_from_slice(chunk);
                })),
            };
            run_test_in(&spec, Some(&te)).unwrap()
        });

        // Wait for LIVE_STREAM_LINE to arrive BEFORE releasing the gate file (proving live streaming
        // happens while the test subprocess is still running, not buffered until exit).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let got = String::from_utf8_lossy(&live_buf.lock().unwrap()).into_owned();
            if got.contains("LIVE_STREAM_LINE\n") {
                assert!(
                    !got.contains("AFTER_GATE_LINE"),
                    "gate has not been touched yet: {got}"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for live streamed output while child was running; got={got:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        std::fs::write(&gate, b"go").unwrap();
        let res = test_handle.join().unwrap();
        assert!(res.status.is_passed(), "{:?}", res.status);
    });

    let final_streamed = String::from_utf8_lossy(&live_buf.lock().unwrap()).into_owned();
    assert_eq!(
        final_streamed, "LIVE_STREAM_LINE\nAFTER_GATE_LINE\n",
        "streamed body must strip setup header and avoid duplicating live chunks: {final_streamed:?}"
    );
    let events = rep.events();
    assert!(
        events.iter().any(|ev| {
            ev.kind == zel_events::EventKind::Progress && ev.message == "Testing //pkg:live"
        }),
        "streamed TestRunner must still emit Progress event: {events:?}"
    );
}

#[test]
fn streamed_test_output_emits_full_trailers_after_setup_line_cleaning() {
    use std::os::unix::fs::PermissionsExt;
    use zel_exec::test_runner::{
        install_test_setup, run_test_in, TestBaseEnv, TestExec, TestSpec, TestStatus,
    };

    let w = ws("stream-trailer-cleaned");
    let er = std::path::Path::new(w.execroot.path_string());
    let rf = er.join("bin/trailer.runfiles/_main");
    std::fs::create_dir_all(&rf).unwrap();
    let exe = er.join("bin/trailer");
    // Emit a `tools/test/test-setup.sh: line ...` line whose prefix is much longer than
    // `external/bazel_tools/tools/test/test-setup.sh: line 270: `, so post-run cleaning shortens
    // `log` before trailers are appended.
    let script = concat!(
        "#!/bin/sh\n",
        "echo '/very/long/sandbox/execroot/prefix/that/gets/shortened/dramatically/by/the/cleaner/tools/test/test-setup.sh: line 9999: simulated setup diagnostic'\n",
        "if [ \"${TOUCH_PREMATURE:-0}\" = \"1\" ]; then\n",
        "  touch \"$TEST_PREMATURE_EXIT_FILE\"\n",
        "fi\n",
        "exit 0\n",
    );
    std::fs::write(&exe, script).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let setup = er.join("test-setup.sh");
    install_test_setup(&setup).unwrap();

    let rt = runtime(
        &w,
        StrategyOptions::from_raw(&["local".into()], &[], &[], &[]).unwrap(),
        4.0,
    );

    // 1. Premature-exit trailer must be streamed in full even after `log` shrank during cleaning.
    let mut premature_env = BTreeMap::new();
    premature_env.insert("TOUCH_PREMATURE".into(), "1".into());
    let premature_spec = TestSpec {
        label: "//pkg:premature".into(),
        exe_runfiles_path: exe.to_string_lossy().into_owned(),
        exe_path: exe.clone(),
        runfiles_dir: er.join("bin/trailer.runfiles"),
        exec_root: er.to_path_buf(),
        workspace_name: "_main".into(),
        test_log_dir: er.join("testlogs/pkg/premature"),
        size: "small".into(),
        timeout_secs: 30,
        shard_count: 0,
        runs_per_test: 1,
        flaky_attempts: 1,
        runs_per_test_detects_flakes: false,
        cancel_concurrent_tests: zel_exec::test_runner::CancelConcurrentTests::Never,
        run_under: None,
        args: vec![],
        env: premature_env,
        base_env: TestBaseEnv {
            action_env: zel_util::action_env::EnvConfig::default().action_environment(false),
            ..Default::default()
        },
        test_filter: None,
        coverage: false,
        coverage_script: None,
        lcov_merger: None,
        coverage_manifest: None,
        zip_undeclared_outputs: false,
        setup_script: setup,
        kill_delay_ms: Some(200),
        test_tmpdir: None,
        check_sharding_support: false,
        test_runner_fail_fast: false,
        unresolved_symlink_inputs: Default::default(),
    };
    let rep1 = Reporter::new();
    let streamed1 = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let streamed1_sink = streamed1.clone();
    let te1 = TestExec {
        runtime: &rt,
        reporter: &rep1,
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
        streamed_out: Some(Arc::new(move |chunk: &[u8]| {
            streamed1_sink.lock().unwrap().extend_from_slice(chunk);
        })),
    };
    let res1 = run_test_in(&premature_spec, Some(&te1)).unwrap();
    assert_eq!(res1.status, TestStatus::Failed);
    let out1 = String::from_utf8_lossy(&streamed1.lock().unwrap()).into_owned();
    assert!(
        out1.ends_with("-- Test exited prematurely (TEST_PREMATURE_EXIT_FILE exists) --\n"),
        "expected full premature-exit trailer in streamed output, got: {out1:?}"
    );

    // 2. Sharding-unsupported diagnostic trailer must also be streamed in full after cleaning.
    let mut shard_spec = premature_spec;
    shard_spec.label = "//pkg:unsharded".into();
    shard_spec.test_log_dir = er.join("testlogs/pkg/unsharded");
    shard_spec.env.clear();
    shard_spec.shard_count = 2;
    shard_spec.check_sharding_support = true;
    let rep2 = Reporter::new();
    let streamed2 = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let streamed2_sink = streamed2.clone();
    let te2 = TestExec {
        runtime: &rt,
        reporter: &rep2,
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
        streamed_out: Some(Arc::new(move |chunk: &[u8]| {
            streamed2_sink.lock().unwrap().extend_from_slice(chunk);
        })),
    };
    let res2 = run_test_in(&shard_spec, Some(&te2)).unwrap();
    assert_eq!(res2.status, TestStatus::NoStatus);
    let out2 = String::from_utf8_lossy(&streamed2.lock().unwrap()).into_owned();
    assert!(
        out2.contains(
            "Sharding requested, but the test runner did not advertise support for it by touching TEST_SHARD_STATUS_FILE."
        ),
        "expected full sharding diagnostic trailer in streamed output, got: {out2:?}"
    );
}

#[test]
fn shards_of_one_test_run_concurrently() {
    use std::os::unix::fs::PermissionsExt;
    use zel_exec::test_runner::{
        install_test_setup, run_test_in, TestBaseEnv, TestExec, TestSpec, TestStatus,
    };

    let w = ws("concurrent-shards");
    let er = std::path::Path::new(w.execroot.path_string());
    std::fs::create_dir_all(er.join("bin/rendezvous.runfiles/_main")).unwrap();
    let exe = er.join("bin/rendezvous");
    let dir = er.join("rendezvous_dir");
    std::fs::create_dir_all(&dir).unwrap();
    // Each shard announces itself and then waits for its sibling: only concurrent shards can
    // both see the other's marker (sequential shards would time out waiting).
    let script = format!(
        "#!/bin/sh\nd='{}'\ntouch \"$d/shard_$TEST_SHARD_INDEX\"\nother=$((1 - TEST_SHARD_INDEX))\ni=0\nwhile [ ! -f \"$d/shard_$other\" ]; do\n  i=$((i + 1))\n  [ $i -gt 400 ] && exit 3\n  sleep 0.025\ndone\nexit 0\n",
        dir.display()
    );
    std::fs::write(&exe, script).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let setup = er.join("test-setup.sh");
    install_test_setup(&setup).unwrap();
    let rt = runtime(
        &w,
        StrategyOptions::from_raw(&["local".into()], &[], &[], &[]).unwrap(),
        4.0,
    );
    let spec = TestSpec {
        label: "//pkg:rendezvous".into(),
        exe_runfiles_path: exe.to_string_lossy().into_owned(),
        exe_path: exe,
        runfiles_dir: er.join("bin/rendezvous.runfiles"),
        exec_root: er.to_path_buf(),
        workspace_name: "_main".into(),
        test_log_dir: er.join("testlogs/pkg/rendezvous"),
        size: "small".into(),
        timeout_secs: 30,
        shard_count: 2,
        runs_per_test: 1,
        flaky_attempts: 1,
        runs_per_test_detects_flakes: false,
        cancel_concurrent_tests: zel_exec::test_runner::CancelConcurrentTests::Never,
        run_under: None,
        args: vec![],
        env: BTreeMap::new(),
        base_env: TestBaseEnv {
            action_env: zel_util::action_env::EnvConfig::default().action_environment(false),
            ..Default::default()
        },
        test_filter: None,
        coverage: false,
        coverage_script: None,
        lcov_merger: None,
        coverage_manifest: None,
        zip_undeclared_outputs: false,
        setup_script: setup,
        kill_delay_ms: Some(200),
        test_tmpdir: None,
        check_sharding_support: false,
        test_runner_fail_fast: false,
        unresolved_symlink_inputs: Default::default(),
    };
    let rep = Reporter::new();
    let te = TestExec {
        runtime: &rt,
        reporter: &rep,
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
    let res = run_test_in(&spec, Some(&te)).unwrap();
    assert_eq!(res.status, TestStatus::Passed);
    assert_eq!(res.attempts.len(), 2);
    assert!(er
        .join("testlogs/pkg/rendezvous/shard_1_of_2/test.log")
        .exists());
    assert!(er
        .join("testlogs/pkg/rendezvous/shard_2_of_2/test.log")
        .exists());
}

#[test]
fn runs_of_one_test_run_concurrently() {
    use std::os::unix::fs::PermissionsExt;
    use zel_exec::test_runner::{
        install_test_setup, run_test_in, TestBaseEnv, TestExec, TestSpec, TestStatus,
    };

    let w = ws("concurrent-runs");
    let er = std::path::Path::new(w.execroot.path_string());
    std::fs::create_dir_all(er.join("bin/rendezvous.runfiles/_main")).unwrap();
    let exe = er.join("bin/rendezvous");
    let dir = er.join("rendezvous_dir");
    std::fs::create_dir_all(&dir).unwrap();
    // Each run announces itself and then waits for the other: only concurrent runs can both see
    // the other's marker (sequential runs would time out waiting).
    let script = format!(
        "#!/bin/sh\nd='{}'\ntouch \"$d/run_$$\"\ni=0\nwhile [ \"$(ls \"$d\" | wc -l)\" -lt 2 ]; do\n  i=$((i + 1))\n  [ $i -gt 400 ] && exit 3\n  sleep 0.025\ndone\nexit 0\n",
        dir.display()
    );
    std::fs::write(&exe, script).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let setup = er.join("test-setup.sh");
    install_test_setup(&setup).unwrap();
    let rt = runtime(
        &w,
        StrategyOptions::from_raw(&["local".into()], &[], &[], &[]).unwrap(),
        4.0,
    );
    let spec = TestSpec {
        label: "//pkg:rendezvous".into(),
        exe_runfiles_path: exe.to_string_lossy().into_owned(),
        exe_path: exe,
        runfiles_dir: er.join("bin/rendezvous.runfiles"),
        exec_root: er.to_path_buf(),
        workspace_name: "_main".into(),
        test_log_dir: er.join("testlogs/pkg/rendezvous"),
        size: "small".into(),
        timeout_secs: 30,
        shard_count: 1,
        runs_per_test: 2,
        flaky_attempts: 1,
        runs_per_test_detects_flakes: false,
        cancel_concurrent_tests: zel_exec::test_runner::CancelConcurrentTests::Never,
        run_under: None,
        args: vec![],
        env: BTreeMap::new(),
        base_env: TestBaseEnv {
            action_env: zel_util::action_env::EnvConfig::default().action_environment(false),
            ..Default::default()
        },
        test_filter: None,
        coverage: false,
        coverage_script: None,
        lcov_merger: None,
        coverage_manifest: None,
        zip_undeclared_outputs: false,
        setup_script: setup,
        kill_delay_ms: Some(200),
        test_tmpdir: None,
        check_sharding_support: false,
        test_runner_fail_fast: false,
        unresolved_symlink_inputs: Default::default(),
    };
    let rep = Reporter::new();
    let te = TestExec {
        runtime: &rt,
        reporter: &rep,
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
    let res = run_test_in(&spec, Some(&te)).unwrap();
    assert_eq!(res.status, TestStatus::Passed);
    assert_eq!(res.attempts.len(), 2);
}

#[test]
fn missing_test_xml_is_produced_by_spawned_generator() {
    use std::os::unix::fs::PermissionsExt;
    use zel_exec::test_runner::{
        install_test_setup, run_test_in, TestBaseEnv, TestExec, TestSpec, TestStatus,
    };

    let w = ws("xml-generator-spawn");
    let er = std::path::Path::new(w.execroot.path_string());
    std::fs::create_dir_all(er.join("bin/nox.runfiles/_main")).unwrap();
    let exe = er.join("bin/nox");

    let script = "#!/bin/sh
echo hello
exit 0
"
    .to_string();
    std::fs::write(&exe, script).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let setup = er.join("test-setup.sh");
    install_test_setup(&setup).unwrap();
    let gen = er.join("fake-generate-xml.sh");
    std::fs::write(
        &gen,
        "#!/bin/sh\nprintf 'GENERATED-BY-SPAWN %s %s %s' \"$3\" \"$4\" \"$TEST_NAME\" > \"$2\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&gen, std::fs::Permissions::from_mode(0o755)).unwrap();
    let rt = runtime(
        &w,
        StrategyOptions::from_raw(&["local".into()], &[], &[], &[]).unwrap(),
        4.0,
    );
    let spec = TestSpec {
        label: "//pkg:nox".into(),
        exe_runfiles_path: exe.to_string_lossy().into_owned(),
        exe_path: exe,
        runfiles_dir: er.join("bin/nox.runfiles"),
        exec_root: er.to_path_buf(),
        workspace_name: "_main".into(),
        test_log_dir: er.join("testlogs/pkg/nox"),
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
        base_env: TestBaseEnv {
            action_env: zel_util::action_env::EnvConfig::default().action_environment(false),
            ..Default::default()
        },
        test_filter: None,
        coverage: false,
        coverage_script: None,
        lcov_merger: None,
        coverage_manifest: None,
        zip_undeclared_outputs: false,
        setup_script: setup,
        kill_delay_ms: Some(200),
        test_tmpdir: None,
        check_sharding_support: false,
        test_runner_fail_fast: false,
        unresolved_symlink_inputs: Default::default(),
    };
    let rep = Reporter::new();
    let te = TestExec {
        runtime: &rt,
        reporter: &rep,
        inputs: vec![],
        execution_info: BTreeMap::new(),
        resources: zel_exec::resources::ResourceSet::default(),
        announce_subcommands: false,
        config_checksum: "deadbeef".into(),
        cache_results: false,
        exclusive: false,
        xml_generator: Some(gen),
        rule_class: String::new(),
        execution_platform: None,
        streamed_out: None,
    };
    let res = run_test_in(&spec, Some(&te)).unwrap();
    assert_eq!(res.status, TestStatus::Passed);
    let xml = std::fs::read_to_string(er.join("testlogs/pkg/nox/test.xml")).unwrap();
    assert_eq!(xml, "GENERATED-BY-SPAWN 0 0 //pkg:nox");
}

#[test]
fn output_filter_compiled_once_and_applied_across_multiple_actions() {
    let w = ws("output-filter-multi");
    let cache = CompactPersistentActionCache::new();
    let fs = LocalFileSystem::default();
    let rt = runtime(&w, StrategyOptions::default(), 4.0);

    let mk_action = |owner: &str, mnemonic: &str, out_name: &str| {
        let owner_lbl = Label::parse_canonical(owner).unwrap();
        let art = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create(out_name),
            owner_lbl.clone(),
        );
        ActionAnalysisMetadata::SpawnAction {
            execution_platform: None,
            owner: owner_lbl,
            mnemonic: mnemonic.into(),
            progress_message: format!("Doing {mnemonic} {owner}"),
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!(
                    "echo out-{out_name}; echo err-{out_name} >&2; echo ok > {}",
                    art.exec_path.path_string()
                ),
            ],
            env: BTreeMap::new().into(),
            inherited_env: Default::default(),
            unset_env: Default::default(),
            inputs: Default::default(),
            outputs: vec![art],
            execution_info: BTreeMap::from([("local".into(), String::new())]).into(),
            tools: Vec::new(),
            unused_inputs_list: None,
            java_compile: None,
            deferred_command_line: None,
            resource_set: Default::default(),
            execute_unconditionally: false,
            owner_is_tool: false,
        }
    };

    // 1. Lazy compilation via `ExecOptions { output_filter: Some(...), ..Default::default() }`
    // populates the shared `CompiledOutputFilter` once and reuses it across clones and actions.
    let opts = ExecOptions {
        runtime: Some(rt.clone()),
        output_filter: Some("^//keep:(alpha|gamma)$".into()),
        ..Default::default()
    };
    assert!(!opts.compiled_output_filter.is_compiled());
    let cloned_opts = opts.clone();
    let reporter = Reporter::new();

    let a_match1 = mk_action("//keep:alpha", "Genrule", "keep/a.out");
    let a_drop = mk_action("//drop:beta", "Genrule", "drop/b.out");
    let a_match2 = mk_action("//keep:gamma", "Genrule", "keep/c.out");
    let a_test = mk_action("//drop:unit_test", "TestRunner", "drop/t.out");

    let r1 = execute_action_with(&a_match1, &w.execroot, &fs, &cache, &reporter, &opts).unwrap();
    assert!(opts.compiled_output_filter.is_compiled());
    // Cloned `ExecOptions` shares the exact same `Arc<OnceLock<...>>` cache.
    assert!(cloned_opts.compiled_output_filter.is_compiled());
    assert_eq!(String::from_utf8_lossy(&r1.stdout).trim(), "out-keep/a.out");
    assert_eq!(String::from_utf8_lossy(&r1.stderr).trim(), "err-keep/a.out");

    let r2 =
        execute_action_with(&a_drop, &w.execroot, &fs, &cache, &reporter, &cloned_opts).unwrap();
    assert!(r2.stdout.is_empty(), "expected filtered stdout to be empty");
    assert!(r2.stderr.is_empty(), "expected filtered stderr to be empty");

    let r3 =
        execute_action_with(&a_match2, &w.execroot, &fs, &cache, &reporter, &cloned_opts).unwrap();
    assert_eq!(String::from_utf8_lossy(&r3.stdout).trim(), "out-keep/c.out");
    assert_eq!(String::from_utf8_lossy(&r3.stderr).trim(), "err-keep/c.out");

    // `TestRunnerAction.showsOutputUnconditionally()` bypasses `--output_filter`.
    let r4 =
        execute_action_with(&a_test, &w.execroot, &fs, &cache, &reporter, &cloned_opts).unwrap();
    assert_eq!(String::from_utf8_lossy(&r4.stdout).trim(), "out-drop/t.out");
    assert_eq!(String::from_utf8_lossy(&r4.stderr).trim(), "err-drop/t.out");

    // 2. Eager pre-compilation via `CompiledOutputFilter::from_pattern` + `Reporter` fallback.
    let precompiled = CompiledOutputFilter::from_pattern("//eager:.*");
    assert!(precompiled.is_compiled());
    assert!(precompiled.show_output("//eager:.*", "//eager:target"));
    assert!(!precompiled.show_output("//eager:.*", "//other:target"));

    let rep_filtered = Reporter::new();
    rep_filtered.set_output_filter(zel_events::OutputFilter::from_regex("^//rep:ok$").unwrap());
    let opts_via_reporter = ExecOptions {
        runtime: Some(rt),
        ..Default::default()
    };
    let r5 = execute_action_with(
        &mk_action("//rep:skip", "Genrule", "rep/skip.out"),
        &w.execroot,
        &fs,
        &cache,
        &rep_filtered,
        &opts_via_reporter,
    )
    .unwrap();
    assert!(r5.stdout.is_empty() && r5.stderr.is_empty());
    let r6 = execute_action_with(
        &mk_action("//rep:ok", "Genrule", "rep/ok.out"),
        &w.execroot,
        &fs,
        &cache,
        &rep_filtered,
        &opts_via_reporter,
    )
    .unwrap();
    assert_eq!(String::from_utf8_lossy(&r6.stdout).trim(), "out-rep/ok.out");
}

#[test]
fn sandboxed_flaky_retry_cleans_failed_attempt_extras() {
    use std::os::unix::fs::PermissionsExt;
    use zel_exec::test_runner::{
        install_test_setup, run_test_in, TestBaseEnv, TestExec, TestSpec, TestStatus,
    };

    let w = ws("sandboxed-flaky-extras");
    let er = std::path::Path::new(w.execroot.path_string());
    let rt = runtime(&w, StrategyOptions::default(), 4.0);
    let setup = er.join("test-setup.sh");
    install_test_setup(&setup).unwrap();
    let rf = er.join("pkg/flaky.runfiles/_main/pkg");
    std::fs::create_dir_all(&rf).unwrap();
    let state_file = w.root.join("sandbox_retry_marker");
    let _ = std::fs::remove_file(&state_file);
    let bin = rf.join("flaky.sh");
    std::fs::write(
        &bin,
        format!(
            concat!(
                "#!/bin/sh\n",
                "set -eu\n",
                "if [ ! -e \"{marker}\" ]; then\n",
                "  touch \"{marker}\"\n",
                "  printf 'warn1\\n' > \"$TEST_WARNINGS_OUTPUT_FILE\"\n",
                "  printf 'unused1\\n' > \"$TEST_UNUSED_RUNFILES_LOG_FILE\"\n",
                "  printf 'infra1\\n' > \"$TEST_INFRASTRUCTURE_FAILURE_FILE\"\n",
                "  printf 'split1\\n' > \"$TEST_LOGSPLITTER_OUTPUT_FILE\"\n",
                "  printf 'err1\\n' > \"$(dirname \"$XML_OUTPUT_FILE\")/test.err\"\n",
                "  printf 'only1' > \"$TEST_UNDECLARED_OUTPUTS_DIR/fail_only.txt\"\n",
                "  printf 'ann1' > \"$TEST_UNDECLARED_OUTPUTS_ANNOTATIONS_DIR/a.part\"\n",
                "  exit 1\n",
                "fi\n",
                "exit 0\n",
            ),
            marker = state_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let log_dir = er.join("testlogs/pkg/flaky");
    let spec = TestSpec {
        label: "//pkg:flaky".into(),
        exe_runfiles_path: "pkg/flaky.sh".into(),
        exe_path: bin,
        runfiles_dir: er.join("pkg/flaky.runfiles"),
        exec_root: er.to_path_buf(),
        workspace_name: "_main".into(),
        test_log_dir: log_dir.clone(),
        size: "small".into(),
        timeout_secs: 30,
        shard_count: 0,
        runs_per_test: 1,
        flaky_attempts: 2,
        runs_per_test_detects_flakes: false,
        cancel_concurrent_tests: zel_exec::test_runner::CancelConcurrentTests::Never,
        run_under: None,
        args: vec![],
        env: BTreeMap::new(),
        base_env: TestBaseEnv {
            action_env: zel_util::action_env::EnvConfig::default().action_environment(false),
            ..Default::default()
        },
        test_filter: None,
        coverage: false,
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
    let rep = Reporter::new();
    let te = TestExec {
        runtime: &rt,
        reporter: &rep,
        inputs: vec!["test-setup.sh".into()],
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
    let res = run_test_in(&spec, Some(&te)).unwrap();
    assert_eq!(res.status, TestStatus::Flaky);
    assert_eq!(res.attempts.len(), 2);

    let att = log_dir.join("test_attempts");
    assert!(att.join("attempt_1.warnings").exists());
    assert!(att.join("attempt_1.unused_runfiles_log").exists());
    assert!(att.join("attempt_1.infrastructure_failure").exists());
    assert!(att.join("attempt_1.raw_splitlogs/test.splitlogs").exists());
    assert!(att.join("attempt_1.err").exists());
    assert!(att.join("attempt_1.outputs/fail_only.txt").exists());
    assert!(att.join("attempt_1.outputs_manifest/MANIFEST").exists());
    assert!(att.join("attempt_1.outputs_manifest/ANNOTATIONS").exists());

    assert!(!log_dir.join("test.warnings").exists());
    assert!(!log_dir.join("test.unused_runfiles_log").exists());
    assert!(!log_dir.join("test.infrastructure_failure").exists());
    assert!(!log_dir.join("test.raw_splitlogs/test.splitlogs").exists());
    assert!(!log_dir.join("test.err").exists());
    assert!(!log_dir.join("test.outputs/fail_only.txt").exists());
    assert!(!log_dir.join("test.outputs_manifest/MANIFEST").exists());
    assert!(!log_dir.join("test.outputs_manifest/ANNOTATIONS").exists());
}

#[test]
fn derived_input_digest_is_computed_once_per_build() {
    let w = ws("output-metadata-store");
    let er = std::path::Path::new(w.execroot.path_string());
    let bin = er.join("bazel-out/k8-fastbuild/bin/pkg");
    std::fs::create_dir_all(&bin).unwrap();
    let mid = out("bazel-out/k8-fastbuild/bin/pkg/mid");
    let cache = CompactPersistentActionCache::new();
    let store = Arc::new(artifact_metadata::ArtifactMetadataStore::new());
    let opts = ExecOptions {
        output_metadata: Some(store.clone()),
        ..Default::default()
    };
    let producer = spawn(
        "Gen",
        "echo one > bazel-out/k8-fastbuild/bin/pkg/mid",
        vec![],
        vec![mid.clone()],
        &[("local", "1")],
    );
    assert!(run(&producer, &w, &cache, &opts).failure.is_none());
    // Two consumers of `mid`, each run twice (cold then up-to-date): `mid` is digested once.
    let consumers: Vec<_> = ["a", "b"]
        .iter()
        .map(|n| {
            spawn(
                "Use",
                &format!(
                    "cp bazel-out/k8-fastbuild/bin/pkg/mid bazel-out/k8-fastbuild/bin/pkg/{n}"
                ),
                vec![mid.clone()],
                vec![out(&format!("bazel-out/k8-fastbuild/bin/pkg/{n}"))],
                &[("local", "1")],
            )
        })
        .collect();
    for c in &consumers {
        assert!(!run(c, &w, &cache, &opts).cache_hit);
    }
    let before = store.computes();
    for c in &consumers {
        assert!(run(c, &w, &cache, &opts).cache_hit);
    }
    // `mid` was digested once while the first consumer ran cold; that entry survives the
    // consumers' own executions (they rewrite only their outputs), so the up-to-date checks reuse it.
    assert_eq!(store.computes() - before, 0);
    assert!(store.hits() >= 1);
    // Re-running the producer drops the memoized digest so consumers rerun.
    let producer_again = spawn(
        "Gen",
        "echo two > bazel-out/k8-fastbuild/bin/pkg/mid",
        vec![],
        vec![mid],
        &[("local", "1")],
    );
    assert!(!run(&producer_again, &w, &cache, &opts).cache_hit);
    assert!(!run(&consumers[0], &w, &cache, &opts).cache_hit);
    assert_eq!(std::fs::read_to_string(bin.join("a")).unwrap(), "two\n");
}

#[test]
fn tree_listing_is_refreshed_after_an_action_changes_the_tree() {
    let w = ws("tree-listing-memo");
    let er = std::path::Path::new(w.execroot.path_string());
    std::fs::create_dir_all(er.join("bazel-out/k8-fastbuild/bin/pkg")).unwrap();
    let mut tree = out("bazel-out/k8-fastbuild/bin/pkg/tree");
    tree.is_tree_artifact = true;
    let producer = |files: &str| {
        spawn(
            "Gen",
            &format!(
                "mkdir -p bazel-out/k8-fastbuild/bin/pkg/tree && cd bazel-out/k8-fastbuild/bin/pkg/tree && touch {files}"
            ),
            vec![],
            vec![tree.clone()],
            &[("local", "1")],
        )
    };
    let consumer = |name: &str| {
        let mut action = Action::new(
            Label::parse_canonical("//pkg:t").unwrap(),
            "TreeConsumer",
            ActionKind::Spawn {
                executable: "/bin/sh".into(),
                arguments: vec![
                    CommandLineArgs {
                        args: vec![
                            "-c".into(),
                            format!("echo \"$@\" > bazel-out/k8-fastbuild/bin/pkg/{name}"),
                            "sh".into(),
                        ],
                        param_file: None,
                        deferred: None,
                    },
                    CommandLineArgs {
                        args: vec![format!(
                            "{}\u{1}\u{1}{}",
                            zel_analysis::args::TREE_MARKER,
                            tree.exec_path
                        )],
                        param_file: None,
                        deferred: None,
                    },
                ],
                shell_command: None,
            },
        );
        action.inputs.push(tree.clone());
        action
            .outputs
            .push(out(&format!("bazel-out/k8-fastbuild/bin/pkg/{name}")));
        action
    };
    let cache = CompactPersistentActionCache::new();
    let opts = ExecOptions {
        output_metadata: Some(Arc::new(artifact_metadata::ArtifactMetadataStore::new())),
        ..Default::default()
    };
    let run_consumer = |name: &str| {
        for a in consumer(name).lower() {
            let r = run(&a, &w, &cache, &opts);
            assert!(r.failure.is_none(), "{:?}", r.failure);
        }
        std::fs::read_to_string(er.join(format!("bazel-out/k8-fastbuild/bin/pkg/{name}"))).unwrap()
    };
    assert!(run(&producer("a.txt"), &w, &cache, &opts).failure.is_none());
    let first = run_consumer("out1");
    assert!(
        first.contains("a.txt") && !first.contains("b.txt"),
        "{first}"
    );
    // A later action rewrites the tree; a consumer analysed afterwards must see the new listing,
    // not the one memoized for the first consumer.
    assert!(run(&producer("a.txt b.txt"), &w, &cache, &opts)
        .failure
        .is_none());
    let second = run_consumer("out2");
    assert!(
        second.contains("a.txt") && second.contains("b.txt"),
        "{second}"
    );
}

#[test]
fn unrelated_actions_keep_memoized_input_digests_but_aliased_outputs_drop_them() {
    let w = ws("output-metadata-deps");
    let er = std::path::Path::new(w.execroot.path_string());
    let bin = er.join("bazel-out/k8-fastbuild/bin/pkg");
    std::fs::create_dir_all(&bin).unwrap();
    let mid = out("bazel-out/k8-fastbuild/bin/pkg/mid");
    let cache = CompactPersistentActionCache::new();
    let store = Arc::new(artifact_metadata::ArtifactMetadataStore::new());
    let opts = ExecOptions {
        output_metadata: Some(store.clone()),
        ..Default::default()
    };
    let gen = |content: &str| {
        spawn(
            "Gen",
            &format!("echo {content} > bazel-out/k8-fastbuild/bin/pkg/mid"),
            vec![],
            vec![mid.clone()],
            &[("local", "1")],
        )
    };
    assert!(run(&gen("one"), &w, &cache, &opts).failure.is_none());
    let consumers: Vec<_> = ["a", "b"]
        .iter()
        .map(|n| {
            spawn(
                "Use",
                &format!(
                    "cp bazel-out/k8-fastbuild/bin/pkg/mid bazel-out/k8-fastbuild/bin/pkg/{n}"
                ),
                vec![mid.clone()],
                vec![out(&format!("bazel-out/k8-fastbuild/bin/pkg/{n}"))],
                &[("local", "1")],
            )
        })
        .collect();
    for c in &consumers {
        assert!(!run(c, &w, &cache, &opts).cache_hit);
    }
    // The digest of `mid` computed for the cold runs is still memoized: an unrelated action that
    // executes (rewriting only its own output) between up-to-date checks does not drop it.
    let before = store.computes();
    assert!(run(&consumers[0], &w, &cache, &opts).cache_hit);
    let unrelated = spawn(
        "Other",
        "echo x > bazel-out/k8-fastbuild/bin/pkg/other",
        vec![],
        vec![out("bazel-out/k8-fastbuild/bin/pkg/other")],
        &[("local", "1")],
    );
    assert!(!run(&unrelated, &w, &cache, &opts).cache_hit);
    assert!(run(&consumers[1], &w, &cache, &opts).cache_hit);
    assert_eq!(store.computes() - before, 0);

    // An input that reaches `mid` through a symlink depends on `mid`'s location: rewriting `mid`
    // must drop it even though no output has the symlink's own path.
    std::os::unix::fs::symlink("mid", bin.join("link")).unwrap();
    let link = out("bazel-out/k8-fastbuild/bin/pkg/link");
    let via_link = spawn(
        "UseLink",
        "cp bazel-out/k8-fastbuild/bin/pkg/link bazel-out/k8-fastbuild/bin/pkg/c",
        vec![link],
        vec![out("bazel-out/k8-fastbuild/bin/pkg/c")],
        &[("local", "1")],
    );
    assert!(!run(&via_link, &w, &cache, &opts).cache_hit);
    assert!(run(&via_link, &w, &cache, &opts).cache_hit);
    assert!(run(&gen("two"), &w, &cache, &opts).failure.is_none());
    assert!(!run(&via_link, &w, &cache, &opts).cache_hit);
    assert_eq!(std::fs::read_to_string(bin.join("c")).unwrap(), "two\n");
}

#[test]
fn rewriting_an_intermediate_symlink_drops_digests_that_resolved_through_it() {
    let w = ws("output-metadata-chain");
    let er = std::path::Path::new(w.execroot.path_string());
    let bin = er.join("bazel-out/k8-fastbuild/bin/pkg");
    std::fs::create_dir_all(&bin).unwrap();
    let cache = CompactPersistentActionCache::new();
    let store = Arc::new(artifact_metadata::ArtifactMetadataStore::new());
    let opts = ExecOptions {
        output_metadata: Some(store),
        ..Default::default()
    };
    for (name, content) in [("c1", "one"), ("c2", "two")] {
        let gen = spawn(
            "Gen",
            &format!("echo {content} > bazel-out/k8-fastbuild/bin/pkg/{name}"),
            vec![],
            vec![out(&format!("bazel-out/k8-fastbuild/bin/pkg/{name}"))],
            &[("local", "1")],
        );
        assert!(run(&gen, &w, &cache, &opts).failure.is_none());
    }
    // a -> b -> c1: the digest of `a` depends on every link of the chain.
    std::os::unix::fs::symlink("c1", bin.join("b")).unwrap();
    std::os::unix::fs::symlink("b", bin.join("a")).unwrap();
    let use_a = spawn(
        "UseChain",
        "cp bazel-out/k8-fastbuild/bin/pkg/a bazel-out/k8-fastbuild/bin/pkg/result",
        vec![out("bazel-out/k8-fastbuild/bin/pkg/a")],
        vec![out("bazel-out/k8-fastbuild/bin/pkg/result")],
        &[("local", "1")],
    );
    assert!(!run(&use_a, &w, &cache, &opts).cache_hit);
    assert!(run(&use_a, &w, &cache, &opts).cache_hit);
    // Re-pointing the middle link changes what `a` resolves to, though neither `a` nor `c1` is
    // an output of the action doing it.
    let retarget = spawn(
        "Retarget",
        "rm -f bazel-out/k8-fastbuild/bin/pkg/b && ln -s c2 bazel-out/k8-fastbuild/bin/pkg/b",
        vec![],
        vec![out("bazel-out/k8-fastbuild/bin/pkg/b")],
        &[("local", "1")],
    );
    assert!(run(&retarget, &w, &cache, &opts).failure.is_none());
    assert!(!run(&use_a, &w, &cache, &opts).cache_hit);
    assert_eq!(
        std::fs::read_to_string(bin.join("result")).unwrap(),
        "two\n"
    );
}
