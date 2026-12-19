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


ITEM_START = re.compile(
    r"(?:pub(?:\([^)]*\))?\s+)?(?:default\s+|async\s+|unsafe\s+|const\s+|extern\b(?:\s*\"\")?\s*)*"
    r"(?:fn|mod|impl|struct|enum|trait|use|type|static|const|let|macro_rules|union|extern)\b|let\b|\{"
)
ATTR = re.compile(r"#(!?)\[")
MOD_DECL = re.compile(r"\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;")


def item_end(masked: str, i: int) -> int:
    """End offset of the construct annotated at `i`. Items end at their `;` or the `}` closing their first block;
    anything else (struct fields, parameters, call arguments, match arms) ends at its `,` or just before the
    delimiter that closes the enclosing list."""
    j = i
    while True:  # skip further attributes
        while j < len(masked) and masked[j].isspace():
            j += 1
        if masked.startswith("#[", j):
            j = match_close(masked, j + 1, "[", "]") + 1
        else:
            break
    is_item = bool(ITEM_START.match(masked, j))
    depth = 0
    angle = 0  # generic arguments (`Name<A, B>`, `Name::<A, B>`); comparisons and `->`/`=>` are not counted
    for k in range(j, len(masked)):
        c = masked[k]
        if c == "<" and (masked[k - 1].isalnum() or masked[k - 1] in "_:"):
            angle += 1
        elif c == ">" and angle and masked[k - 1] not in "-=":
            angle -= 1
        elif c in "([":
            depth += 1
        elif c in ")]":
            depth -= 1
            if depth < 0:
                return k - 1
        elif c == "{" and depth == 0:
            return match_close(masked, k, "{", "}")
        elif c == "}" and depth == 0:
            return k - 1
        elif c == ";" and depth == 0:
            return k
        elif c == "," and depth == 0 and angle == 0 and not is_item:
            return k
    return len(masked) - 1


def path_attr(src: str, masked: str, a: int, b: int):
    """The `#[path = "..."]` string of the item spanning [a, b), read from the unmasked source."""
    m = re.search(r"#\[\s*path\s*=", masked[a:b])
    if not m:
        return None
    q = re.match(r'#\[\s*path\s*=\s*"([^"]+)"', src[a + m.start():])
    return q.group(1) if q else None


def top_level_mods(src: str, masked: str):
    """`mod name;` declarations at brace depth 0 (nested inline modules would change the file layout)."""
    out, depth, i = [], 0, 0
    for m in re.finditer(r"[{}]|\bmod\s+\w+\s*;", masked):
        if m.group(0) == "{":
            depth += 1
        elif m.group(0) == "}":
            depth -= 1
        elif depth == 0:
            name = re.search(r"mod\s+(\w+)", m.group(0)).group(1)
            start = max(masked.rfind(";", 0, m.start()), masked.rfind("}", 0, m.start()), masked.rfind("{", 0, m.start())) + 1
            out.append((path_attr(src, masked, start, m.end()), name))
    return out


def scan_file(path: pathlib.Path, rel: str, force_test: bool):
    """Returns (problems, test-only module files declared by this file)."""
    src = path.read_text(encoding="utf-8", errors="replace")
    masked = mask(src)
    skipped, test_mods = [], []
    for m in ATTR.finditer(masked):
        if any(a <= m.start() < b for a, b in skipped):
            continue
        end = match_close(masked, m.end() - 1, "[", "]")
        body = re.sub(r"\s+", "", masked[m.end():end])
        cm = re.fullmatch(r"cfg\((.*)\)", body)
        if not (cm and requires_test(cm.group(1))):
            continue
        if m.group(1):
            # `#![cfg(test)]` before any code makes the whole file test-only; elsewhere it is not file-level.
            if re.fullmatch(r"(?:\s*#!\[[^\]]*\])*\s*", masked[:m.start()]):
                return [], top_level_mods(src, masked)
            continue
        stop = item_end(masked, end + 1)
        skipped.append((m.start(), stop + 1))
        d = MOD_DECL.fullmatch(masked, end + 1, stop + 1)
        if d:
            test_mods.append((path_attr(src, masked, end + 1, stop + 1), d.group(1)))
    if force_test:
        return [], top_level_mods(src, masked)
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
