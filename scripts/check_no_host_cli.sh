#!/usr/bin/env bash
# Guard for #60: production code must not shell out to host POSIX utilities (tar, gzip, git, find, ...), so
# Zel keeps working in distroless containers and on Windows. Only code before the first `#[cfg(test)]` of a file
# is checked. Intentional exceptions (user-supplied commands, platform tools) are listed in ALLOWED below as
# `file:tool` pairs.
set -euo pipefail
cd "$(dirname "$0")/.."

ALLOWED='
crates/zel-server/src/lib.rs:/bin/sh
crates/zel-client/src/daemon_client.rs:/usr/bin/systemd-run
crates/zel-sandbox/src/sandbox.rs:/usr/bin/xcode-select
crates/zel-sandbox/src/sandbox.rs:/usr/bin/xcrun
'
TOOLS='tar|gzip|gunzip|unzip|zip|xz|bzip2|zstd|bsdtar|7z|git|patch|curl|wget|sh|bash|find|chmod|chown|rm|cp|mv|ln|date|uname|sysctl|nproc|(/usr)?/s?bin/[A-Za-z0-9_.-]+'

fail=0
while IFS= read -r f; do
  limit=$(grep -n '^#\[cfg(.*test' "$f" | head -1 | cut -d: -f1 || true)
  limit=${limit:-999999999}
  while IFS=: read -r n rest; do
    [ "$n" -lt "$limit" ] || continue
    tool=$(printf '%s' "$rest" | grep -oE "Command::new\(\"($TOOLS)\"" | head -1 | sed -E 's/Command::new\("//; s/"$//' || true)
    [ -n "$tool" ] || continue
    if ! printf '%s' "$ALLOWED" | grep -qxF "$f:$tool"; then
      echo "$f:$n: production code runs host tool '$tool'; use native Rust or add an intentional exception to scripts/check_no_host_cli.sh" >&2
      fail=1
    fi
  done < <(grep -n 'Command::new("' "$f" || true)
done < <(find crates -name '*.rs' -path '*/src/*' | sort)
exit $fail
