#!/usr/bin/env python3
"""Guard for #60: production code must not shell out to host POSIX utilities (tar, gzip, git, find, ...), so Zel
keeps working in distroless containers and on Windows.

Test-only code is ignored: an item (module, fn, impl, use, statement, ...) annotated with a `#[cfg(...)]` whose
predicate requires `test` (`test`, `all(test, ...)`; not `not(test)`) is skipped through the end of the item, as are
files pulled in by such a `mod x;` (and files with a top-level `#![cfg(test)]`). Comments, string literals (including
raw and multi-line ones) and char literals are masked first, so braces or `Command::new` text inside them never count.
Everything else is scanned for `Command::new("<host tool>")`. Intentional exceptions are listed in ALLOWED.
"""
import pathlib
import re
import sys

ALLOWED = {
    # `workspace_status_command` is a user-supplied shell command line.
    ("crates/zel-server/src/lib.rs", "/bin/sh"),
    # Bazel's `PsInfoCollector` reads worker memory from `ps` on non-Linux Unix; the macOS-only network byte
    # counters come from `netstat -ib` (no stable native API without private frameworks).
    ("crates/zel-server/src/sys.rs", "ps"),
    ("crates/zel-server/src/sys.rs", "netstat"),
    # `--experimental_run_in_user_cgroup` starts the server through systemd.
    ("crates/zel-client/src/daemon_client.rs", "/usr/bin/systemd-run"),
    # Bazel itself resolves the macOS SDK through these.
    ("crates/zel-sandbox/src/sandbox.rs", "/usr/bin/xcode-select"),
    ("crates/zel-sandbox/src/sandbox.rs", "/usr/bin/xcrun"),
}
TOOLS = re.compile(
    r'Command::new\(\s*"(tar|gzip|gunzip|unzip|zip|xz|bzip2|zstd|bsdtar|7z|git|patch|curl|wget|sh|bash|find|chmod|'
    r'chown|rm|cp|mv|ln|date|uname|sysctl|nproc|ps|netstat|lsof|kill|pkill|which|env|id|whoami|hostname|'
    r'(?:/usr)?/s?bin/[A-Za-z0-9_.-]+)"'
)


def mask(src: str) -> str:
    """Replaces comments, string literals and char literals with spaces (newlines kept; offsets preserved)."""
    out = list(src)
    n, i = len(src), 0

    def blank(a: int, b: int):
        for k in range(a, min(b, n)):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        c = src[i]
        if src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j == -1 else j
            blank(i, j)
            i = j
        elif src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth += 1
                    j += 2
                elif src.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            blank(i, j)
            i = j
        elif c in "rb" and re.match(r'(?:br|r)(#*)"', src[i:i + 40]) and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            m = re.match(r'(?:br|r)(#*)"', src[i:i + 40])
            close = '"' + m.group(1)
            j = src.find(close, i + m.end())
            j = n if j == -1 else j + len(close)
            blank(i, j)
            i = j
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            blank(i, j + 1)
            i = j + 1
        elif c == "'":
            m = re.match(r"'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^\\'])'", src[i:i + 14])
            if m:
                blank(i, i + m.end())
                i += m.end()
            else:
                i += 1  # lifetime
        else:
            i += 1
    return "".join(out)


def requires_test(pred: str) -> bool:
    """True when the cfg predicate (whitespace stripped) can only hold in test builds."""
    if pred == "test":
        return True
    m = re.fullmatch(r"all\((.*)\)", pred)
    return bool(m) and any(requires_test(p) for p in split_top(m.group(1)))


def split_top(s: str):
    out, depth, cur = [], 0, ""
    for ch in s:
        depth += (ch == "(") - (ch == ")")
        if ch == "," and depth == 0:
            out.append(cur)
            cur = ""
        else:
            cur += ch
    if cur:
        out.append(cur)
    return out


def match_close(masked: str, i: int, open_ch: str, close_ch: str) -> int:
    depth = 0
    for j in range(i, len(masked)):
        if masked[j] == open_ch:
            depth += 1
        elif masked[j] == close_ch:
            depth -= 1
            if depth == 0:
                return j
    return len(masked) - 1


def item_end(masked: str, i: int) -> int:
    """End offset of the item starting at `i`: its `;` at nesting depth 0, or the `}` closing its first block."""
    depth = 0
    for j in range(i, len(masked)):
        c = masked[j]
        if c in "([":
            depth += 1
        elif c in ")]":
            depth -= 1
        elif c == "{" and depth == 0:
            return match_close(masked, j, "{", "}")
        elif c == ";" and depth == 0:
            return j
    return len(masked) - 1


ATTR = re.compile(r"#(!?)\[")


def scan_file(path: pathlib.Path, rel: str, force_test: bool):
    """Returns (problems, test-only module files declared by this file)."""
    src = path.read_text(encoding="utf-8", errors="replace")
    masked = mask(src)
    skipped, test_mods, all_mods = [], [], []
    for m in ATTR.finditer(masked):
        if any(a <= m.start() < b for a, b in skipped):
            continue
        end = match_close(masked, m.end() - 1, "[", "]")
        body = re.sub(r"\s+", "", masked[m.end():end])
        cm = re.fullmatch(r"cfg\((.*)\)", body)
        if not (cm and requires_test(cm.group(1))):
            continue
        if m.group(1):  # `#![cfg(test)]`: the whole file is test-only
            return [], []
        stop = item_end(masked, end + 1)
        skipped.append((m.start(), stop + 1))
        head = src[m.start():stop + 1]
        mod = re.search(r'(?:#\[path\s*=\s*"([^"]+)"\]\s*)?(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;', head)
        if mod:
            test_mods.append((mod.group(1), mod.group(2)))
    for mod in re.finditer(r'(?:#\[path\s*=\s*"([^"]+)"\]\s*)?(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;', masked):
        all_mods.append((mod.group(1), mod.group(2)))
    if force_test:
        return [], all_mods
    problems = []
    for t in TOOLS.finditer(src):
        pos = t.start()
        if masked[pos] == " " or any(a <= pos < b for a, b in skipped):
            continue
        if (rel, t.group(1)) in ALLOWED:
            continue
        no = src.count("\n", 0, pos) + 1
        problems.append(
            f"{rel}:{no}: production code runs host tool '{t.group(1)}'; use native Rust or add an intentional "
            f"exception to scripts/check_no_host_cli.py"
        )
    return problems, test_mods


def resolve(path: pathlib.Path, explicit, name: str):
    base = path.parent
    if explicit:
        return [base / explicit]
    if path.name in ("lib.rs", "main.rs", "mod.rs"):
        return [base / f"{name}.rs", base / name / "mod.rs"]
    return [base / path.stem / f"{name}.rs", base / path.stem / name / "mod.rs"]


def main() -> int:
    root = pathlib.Path(__file__).resolve().parent.parent
    files = sorted(root.glob("crates/*/src/**/*.rs"))
    test_files = set()
    problems = []
    # Pass 1 discovers test-only module files; pass 2 scans everything else.
    for path in files:
        _, mods = scan_file(path, path.relative_to(root).as_posix(), False)
        for explicit, name in mods:
            test_files.update(c.resolve() for c in resolve(path, explicit, name) if c.exists())
    grew = True
    while grew:  # modules declared inside test-only files are test-only too
        grew = False
        for path in list(test_files):
            _, mods = scan_file(path, "", True)
            for explicit, name in mods:
                for c in resolve(path, explicit, name):
                    if c.exists() and c.resolve() not in test_files:
                        test_files.add(c.resolve())
                        grew = True
    for path in files:
        if path.resolve() in test_files:
            continue
        p, _ = scan_file(path, path.relative_to(root).as_posix(), False)
        problems += p
    for p in problems:
        print(p, file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
