`bazel-9.3.2-workspace-os.log` is the first delimited WorkspaceEvent emitted by
Bazel 9.3.2 with `--experimental_workspace_rules_log_file` during a build using
a module extension. It contains only the path-independent built-in `os` event.
The expected text in `workspace_log_cli.rs` was checked with `protoc` using
Bazel's 9.3.2 `workspace_log.proto`.

`bazel-9.3.2-execlog.binary` is an unmodified binary execution log from Bazel
9.3.2 running two dependent genrules on macOS, with `--execution_log_binary_file`.
It contains no workspace-absolute paths. The first action produces the input
of the second action, which exercises producer-before-consumer sorting.

To generate new binary, JSON, and compact logs for differential tests, create
an isolated temporary workspace containing:

```starlark
# MODULE.bazel
module(name = "exec_log_fixture")
```

```starlark
# BUILD.bazel
genrule(name = "first", outs = ["first.txt"], cmd = "echo hello > $@")
genrule(name = "second", srcs = [":first"], outs = ["second.txt"], cmd = "cat $< > $@")
```

From that workspace, set `work` to an absolute, empty temporary directory and
run the following. Separate output bases ensure each build executes its actions.
Logs can contain environment variables and paths: inspect and sanitize them
before adding fixtures or sharing them.

```bash
for format in binary json compact; do
  USE_BAZEL_VERSION=9.3.2 bazel --batch --output_base="$work/ob-$format" \
    build --jobs=2 --lockfile_mode=off \
    "--execution_log_${format}_file=$work/exec.$format" //:second
done
```

For workspace logs, use an isolated workspace with a module extension whose
repository rule calls `ctx.file` and `ctx.read`, then build a target referring
to the generated repository with `--experimental_workspace_rules_log_file`.
The checked-in workspace fixture contains only the initial built-in `os` event,
not the path-bearing repository events.
