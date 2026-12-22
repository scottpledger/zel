// Copyright 2026 The Bazel Authors. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Port of Bazel's `ShellEscaper` (`com.google.devtools.build.lib.shell.ShellUtils`-adjacent
//! `ShellEscaper.escapeString`), shared by param files, test commands and spawn descriptions.

/// Quotes `s` for a POSIX shell the way Bazel's `ShellEscaper.escapeString` does: ASCII
/// alphanumerics and `@%-_+:,./` are safe, `~` is safe except as the first character, `=` is not
/// safe (so a leading `VAR=val` word is never read as an assignment), and everything else, as
/// well as the empty string, is wrapped in single quotes with `'` written as `'\''`.
pub fn escape_string(s: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "@%-_+:,./".contains(c);
    if !s.is_empty()
        && (s.chars().all(safe) || (!s.starts_with('~') && s.chars().all(|c| safe(c) || c == '~')))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::escape_string;

    #[test]
    fn follows_shell_escaper() {
        assert_eq!(escape_string(""), "''");
        assert_eq!(escape_string("a/b-c_d.e"), "a/b-c_d.e");
        assert_eq!(escape_string("a=b"), "'a=b'");
        assert_eq!(escape_string("~foo"), "'~foo'");
        assert_eq!(escape_string("a~b"), "a~b");
        assert_eq!(escape_string("it's"), "'it'\\''s'");
        assert_eq!(escape_string("a b"), "'a b'");
        assert_eq!(escape_string("é"), "'é'");
    }

    /// The copy of this function that `zel-server` carried.
    fn server_copy(s: &str) -> String {
        if !s.is_empty()
            && !s.starts_with('~')
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "@%+:,./-_~".contains(c))
        {
            s.to_string()
        } else {
            format!("'{}'", s.replace('\'', "'\\''"))
        }
    }

    #[test]
    fn matches_the_other_copies_on_every_short_string() {
        let alphabet = ['a', '0', '~', '=', '\'', ' ', '/', '$', 'é', '-'];
        let mut cur = vec![String::new()];
        for _ in 0..5 {
            let mut next = Vec::new();
            for s in &cur {
                assert_eq!(escape_string(s), server_copy(s), "input {s:?}");
                for c in alphabet {
                    next.push(format!("{s}{c}"));
                }
            }
            cur = next;
        }
    }
}
