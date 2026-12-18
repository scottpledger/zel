#!/usr/bin/env bash
# Lightweight consistency check for the parity docs (run in CI and before sending a PR).
#   1. README.md crate table lists exactly the workspace members of Cargo.toml.
#   2. Relative markdown links in the hand-written docs resolve (the generated docs/bazel-code-differences snapshot is skipped; see #66).
#   3. zel_differences.md carries no rotting size claims ("N lines", percentages).
set -euo pipefail
cd "$(dirname "$0")/.."
fail=0

members=$(sed -n '/^members = \[/,/^\]/p' Cargo.toml | grep -o 'crates/[a-z0-9_-]*' | sed 's|crates/||' | sort)
table=$(grep -o '^| `zel-[a-z0-9_-]*`' README.md | grep -o 'zel-[a-z0-9_-]*' | sort)
if [ "$members" != "$table" ]; then
  echo "README.md crate table does not match Cargo.toml workspace members:" >&2
  diff <(echo "$members") <(echo "$table") >&2 || true
  fail=1
fi

for f in README.md AGENTS.md CONTRIBUTING.md AGENT_NOTES.md zel_differences.md $(find docs -name "*.md" -not -path "docs/bazel-code-differences/*"); do
  dir=$(dirname "$f")
  while IFS= read -r link; do
    target=${link%%#*}
    [ -z "$target" ] && continue
    case "$target" in http*|mailto:*) continue ;; esac
    if [ ! -e "$dir/$target" ]; then
      echo "$f: broken relative link: $link" >&2
      fail=1
    fi
  done < <(grep -o ']([^)]*)' "$f" | sed 's/^](//; s/)$//')
done

if grep -nE '[0-9][0-9,.]*[ -]?k? *lines?( of| \()|~?[0-9]+(\.[0-9]+)?% ' zel_differences.md >&2; then
  echo "zel_differences.md: avoid hard-coded line counts and percentages; link to code or a harness instead." >&2
  fail=1
fi

exit $fail
