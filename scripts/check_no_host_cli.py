#!/usr/bin/env python3
"""Guard for #60: production code must not shell out to host POSIX utilities (tar, gzip, git, find, ...), so Zel
keeps working in distroless containers and on Windows.

Test-only items are skipped: an item (module, fn, impl, use, ...) annotated with a `#[cfg(...)]` whose predicate
requires `test` (`test`, `all(test, ...)`; not `not(test)`) is ignored through the end of its brace block (or `;`).
Everything else is scanned for `Command::new("<host tool>")`. Intentional exceptions are listed in ALLOWED.
Braces inside string/char literals and comments are ignored by a small tokenizer.
"""
import pathlib
import re
import sys

ALLOWED = {
    # `workspace_status_command` is a user-supplied shell command line.
    ("crates/zel-server/src/lib.rs", "/bin/sh"),
    # `--experimental_run_in_user_cgroup` starts the server through systemd.
    ("crates/zel-client/src/daemon_client.rs", "/usr/bin/systemd-run"),
    # Bazel itself resolves the macOS SDK through these.
    ("crates/zel-sandbox/src/sandbox.rs", "/usr/bin/xcode-select"),
    ("crates/zel-sandbox/src/sandbox.rs", "/usr/bin/xcrun"),
}
TOOLS = re.compile(
    r'Command::new\(\s*"(tar|gzip|gunzip|unzip|zip|xz|bzip2|zstd|bsdtar|7z|git|patch|curl|wget|sh|bash|find|chmod|'
    r'chown|rm|cp|mv|ln|date|uname|sysctl|nproc|(?:/usr)?/s?bin/[A-Za-z0-9_.-]+)"'
)
CFG = re.compile(r'#\[cfg\((.*)\)\]\s*$')


def requires_test(pred: str) -> bool:
    """True when the cfg predicate can only hold in test builds."""
    pred = pred.strip()
    if pred == "test":
        return True
    m = re.fullmatch(r'all\((.*)\)', pred)
    if m:
        return any(requires_test(p) for p in split_top(m.group(1)))
    return False


def split_top(s: str):
    out, depth, cur = [], 0, ""
    for ch in s:
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        if ch == "," and depth == 0:
            out.append(cur)
            cur = ""
        else:
            cur += ch
    if cur.strip():
        out.append(cur)
    return out


def code_only(line: str) -> str:
    """Drops string/char literals and `//` comments so braces inside them are not counted."""
    out, i, n = [], 0, len(line)
    while i < n:
        c = line[i]
        if line.startswith("//", i):
            break
        if c == '"':
            i += 1
            while i < n and line[i] != '"':
                i += 2 if line[i] == "\\" else 1
            i += 1
            continue
        if c == "'" and i + 2 < n and (line[i + 2] == "'" or (line[i + 1] == "\\" and "'" in line[i + 2:i + 5])):
            j = line.find("'", i + 2)
            i = j + 1 if j != -1 else n
            continue
        out.append(c)
        i += 1
    return "".join(out)


def scan(path: pathlib.Path):
    rel = path.as_posix()
    lines = path.read_text(encoding="utf-8", errors="replace").split("\n")
    problems = []
    skip_pending = False  # a test cfg attribute was seen; the next item is test-only
    depth = 0  # brace depth inside a skipped item (0 = not skipping)
    skipping = False
    for no, raw in enumerate(lines, 1):
        stripped = raw.strip()
        code = code_only(raw)
        if skipping:
            depth += code.count("{") - code.count("}")
            if depth <= 0 or (depth == 0 and code.rstrip().endswith(";")):
                skipping = False
            continue
        m = CFG.match(stripped)
        if m and requires_test(m.group(1)):
            skip_pending = True
            continue
        if skip_pending:
            if stripped.startswith("#["):
                continue  # further attributes of the same item
            skip_pending = False
            opens, closes = code.count("{"), code.count("}")
            if opens == 0 and code.rstrip().endswith(";"):
                continue  # one-line item (use, type alias, ...)
            depth = opens - closes
            skipping = depth > 0 or opens == 0
            if opens and depth <= 0:
                skipping = False
            continue
        t = TOOLS.search(raw)
        if t and (rel, t.group(1)) not in ALLOWED:
            problems.append(
                f"{rel}:{no}: production code runs host tool '{t.group(1)}'; use native Rust or add an intentional "
                f"exception to scripts/check_no_host_cli.py"
            )
    return problems


def main() -> int:
    root = pathlib.Path(__file__).resolve().parent.parent
    problems = []
    for path in sorted(root.glob("crates/*/src/**/*.rs")):
        problems += scan(path.relative_to(root))
    for p in problems:
        print(p, file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    import os

    os.chdir(pathlib.Path(__file__).resolve().parent.parent)
    sys.exit(main())
