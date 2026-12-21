//! `--experimental_repo_remote_exec`: remotable repository rules run `rctx.execute` on the
//! remote executor.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zel_bzlmod::repo_remote_exec::{RemoteExecOutput, RepoRemoteExecutor};
use zel_bzlmod::resolve::{resolve, CheckMode, ResolveOptions};
use zel_bzlmod::rt::{ExternalOptions, Rt};

/// Arguments, inputs, exec properties, environment and working directory.
type Call = (
    Vec<String>,
    BTreeMap<String, PathBuf>,
    BTreeMap<String, String>,
    BTreeMap<String, String>,
    String,
);

#[derive(Debug, Default)]
struct Recorder {
    calls: Mutex<Vec<Call>>,
}

impl RepoRemoteExecutor for Recorder {
    fn execute(
        &self,
        arguments: &[String],
        input_files: &BTreeMap<String, PathBuf>,
        execution_properties: &BTreeMap<String, String>,
        environment: &BTreeMap<String, String>,
        working_directory: &str,
        _timeout: Duration,
    ) -> Result<RemoteExecOutput, String> {
        self.calls.lock().unwrap().push((
            arguments.to_vec(),
            input_files.clone(),
            execution_properties.clone(),
            environment.clone(),
            working_directory.to_string(),
        ));
        Ok(RemoteExecOutput {
            exit_code: 7,
            stdout: b"remote-out".to_vec(),
            stderr: b"remote-err".to_vec(),
        })
    }
}

fn workspace(
    name: &str,
    rule_kwargs: &str,
    impl_body: &str,
) -> (PathBuf, PathBuf, Arc<zel_bzlmod::resolve::Resolution>) {
    let root = std::env::temp_dir().join(format!("zel-rre-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        ws.join("MODULE.bazel"),
        "module(name = \"root\")\next = use_extension(\"//:ext.bzl\", \"ext\")\nuse_repo(ext, \"generated\")\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "").unwrap();
    std::fs::write(ws.join("data.txt"), "data").unwrap();
    std::fs::write(
        ws.join("ext.bzl"),
        format!(
            r#"
def _repo_impl(rctx):
    rctx.file("BUILD", "")
{impl_body}

_repo = repository_rule(
    implementation = _repo_impl,
    {rule_kwargs}
)

def _ext_impl(mctx):
    _repo(name = "generated", exec_properties = {{"OSFamily": "linux"}})

ext = module_extension(implementation = _ext_impl)
"#
        ),
    )
    .unwrap();
    // The vendored registry has everything `bazel_tools` depends on.
    let reg = root.join("reg");
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/make_vendored_registry.py");
    let ok = ["python3", "python"].iter().any(|py| {
        std::process::Command::new(py)
            .arg(&script)
            .arg(&reg)
            .status()
            .is_ok_and(|s| s.success())
    });
    assert!(
        ok,
        "python3 or python is required to build the vendored test registry"
    );
    let mut ropts = ResolveOptions::new(ws.clone());
    ropts.registries = vec![zel_bzlmod::file_url_for_path(&reg)];
    ropts.check_direct_dependencies = CheckMode::Off;
    ropts.bazel_compatibility_mode = CheckMode::Off;
    let graph = Arc::new(resolve(&ropts).unwrap());
    (root, ws, graph)
}

#[test]
fn remotable_rules_execute_remotely_with_label_inputs_and_exec_properties() {
    let (root, ws, graph) = workspace(
        "ok",
        "remotable = True,",
        r#"    r = rctx.execute(["tool", Label("//:data.txt"), "plain"], environment = {"A": "1"}, working_directory = "wd")
    rctx.file("out.txt", "%d|%s|%s" % (r.return_code, r.stdout, r.stderr))"#,
    );
    let recorder = Arc::new(Recorder::default());
    let rt = Rt::new(
        ExternalOptions {
            output_base: root.join("ob"),
            workspace_root: ws.clone(),
            experimental_repo_remote_exec: true,
            repo_remote_executor: Some(recorder.clone()),
            ..Default::default()
        },
        graph,
    );
    let dir = rt.fetch_repo("+ext+generated").unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt")).unwrap(),
        "7|remote-out|remote-err"
    );
    let calls = recorder.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let (args, inputs, props, env, wd) = &calls[0];
    assert_eq!(args, &["tool", "data.txt", "plain"]);
    assert_eq!(inputs["data.txt"], ws.join("data.txt"));
    assert_eq!(props["OSFamily"], "linux");
    assert_eq!(env, &BTreeMap::from([("A".to_string(), "1".to_string())]));
    assert_eq!(wd, "wd");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn remotable_requires_the_flag_and_remote_arguments_must_be_strings_or_labels() {
    let (root, ws, graph) = workspace("noflag", "remotable = True,", "    pass");
    let rt = Rt::new(
        ExternalOptions {
            output_base: root.join("ob"),
            workspace_root: ws,
            ..Default::default()
        },
        graph,
    );
    let e = rt.fetch_repo("+ext+generated").unwrap_err();
    assert!(e.contains("parameter 'remotable' is experimental"), "{e}");

    let (root2, ws2, graph2) = workspace(
        "badarg",
        "remotable = True,",
        r#"    rctx.execute(["tool", rctx.path("x")])"#,
    );
    let rt = Rt::new(
        ExternalOptions {
            output_base: root2.join("ob"),
            workspace_root: ws2,
            experimental_repo_remote_exec: true,
            repo_remote_executor: Some(Arc::new(Recorder::default())),
            ..Default::default()
        },
        graph2,
    );
    let e = rt.fetch_repo("+ext+generated").unwrap_err();
    assert!(
        e.contains("Argument 1 of execute is neither a label nor string."),
        "{e}"
    );
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&root2);
}
