# Evaluation: regex, glob and path-pattern matching (#339, part of #341)

**Decision: keep the custom code for both. Do not add `regex`, `fancy-regex` or `globset`.**

## Java regex (`zel-util/src/java_regex.rs`)

Used by query `filter()`/`kind()`/`attr()`, `--output_filter`-style options and similar, so the
observable behavior is `java.util.regex.Pattern`, not "some regex".

| Feature used by Java patterns | `regex` | `fancy-regex` | `java_regex.rs` |
| --- | --- | --- | --- |
| Look-around, back-references | no | yes | yes |
| Possessive quantifiers, atomic groups | no | atomic only (no `*+`/`++`/`?+`) | yes |
| `&&` class intersection, nested classes | partial syntax | partial | yes |
| `\p{javaLowerCase}`, `\p{javaMirrored}`, `\p{IsLatin}` and other Java property names | no | no | yes |
| Inline flags `(?idmsux-idmsux)` with Java meanings (`(?d)`, `(?u)` UNICODE_CASE) | different set | different set | yes |
| `\G`, `\h`, `\H`, `\Q..\E`, `\cX`, `\0nn` | mostly no | mostly no | yes |
| Backtracking order identical to Java (matters for which group captures what) | leftmost-first, but no backtracking engine | backtracking for fancy parts only | yes |

A translation layer in front of `fancy-regex` would have to rewrite possessive quantifiers into
atomic groups, map every Java property name to Unicode tables, and re-implement the flag
semantics. That is most of the 1.8k lines again, plus a second engine whose edge-case behavior
differs from Java's, so the swap would add risk without deleting code. The engine already has an
extensive Java-semantics test suite.

Revisit only if (a) a Java-regex-compatible crate appears, or (b) profiling shows pathological
backtracking on real patterns (then add a step budget rather than swap the engine).

## Glob (`zel-vfs` `glob_matches`)

The matcher is ~50 lines. A differential spike against `globset` 0.4 (`literal_separator(true)`)
over 16 patterns x 15 paths found 17 disagreements. The zel matcher was written to follow
Bazel's `UnixGlob`, and the disagreements are all on edge cases where `globset` behaves
differently:

- `a/**` and `**/a/**` match `a` itself in zel (`**` may match zero path segments, including a
  trailing one); `globset` does not.
- The empty path is not matched by `*` in zel; `globset` matches it.
- A pattern ending in `/` (`**/`) never matches a file path in zel; `globset` matches everything.

Matching must also follow Bazel's directory traversal rules (symlinks, excluded directories,
case sensitivity, sorted results), which live in the walker, not in the pattern matcher, and
`globset` offers no help there. Swapping the matcher would need a compatibility shim larger than
the code it replaces.

## Other `regex_*` helpers

The helpers in zel-options, zel-analysis, zel-exec and zel-bzlmod are thin wrappers over
`java_regex` (30 call sites) and follow the same decision.

The spike was a throwaway crate calling `zel_vfs::glob_matches` and a `globset` matcher over the
pattern/path grid above; rebuild it if either side's semantics change.
