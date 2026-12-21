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

//! `SpellChecker.editDistance`: the bounded Levenshtein distance Bazel uses for "did you mean"
//! suggestions, shared by every spell checker in the workspace.

/// Levenshtein distance between `s1` and `s2` (compared by `char`), or `None` when it exceeds
/// `max` (the early exit Bazel's `SpellChecker.editDistance` takes by returning -1).
pub fn edit_distance(s1: &str, s2: &str, max: usize) -> Option<usize> {
    if s1 == s2 {
        return Some(0);
    }
    let a: Vec<char> = s1.chars().collect();
    let b: Vec<char> = s2.chars().collect();
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        row[0] = i;
        let mut best_in_row = row[0];
        let mut previous = i - 1;
        for j in 1..=b.len() {
            let old = row[j];
            row[j] = std::cmp::min(
                previous + usize::from(a[i - 1] != b[j - 1]),
                1 + std::cmp::min(row[j - 1], row[j]),
            );
            previous = old;
            best_in_row = best_in_row.min(row[j]);
        }
        if best_in_row > max {
            return None;
        }
    }
    (row[b.len()] <= max).then_some(row[b.len()])
}

#[cfg(test)]
mod tests {
    use super::edit_distance;

    #[test]
    fn distances_and_cutoffs() {
        assert_eq!(edit_distance("kitten", "kitten", 0), Some(0));
        assert_eq!(edit_distance("kitten", "sitting", 3), Some(3));
        assert_eq!(edit_distance("kitten", "sitting", 2), None);
        assert_eq!(edit_distance("abc", "abcdefgh", 2), None);
        assert_eq!(edit_distance("", "abc", 3), Some(3));
        assert_eq!(edit_distance("héllo", "hello", 1), Some(1));
    }
}
