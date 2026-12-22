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

//! Lenient percent-decoding shared by the URL, credential and netrc code.

use percent_encoding::percent_decode;

/// Decodes `%XX` escapes (either hex case) and replaces invalid UTF-8 with U+FFFD. A `%` that
/// is not followed by two hex digits is kept as is, so malformed input never fails or panics.
pub fn percent_decode_lossy(s: &str) -> String {
    let bytes: Vec<u8> = percent_decode(s.as_bytes()).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::percent_decode_lossy;

    /// The hand-written decoder this module replaced, kept as the reference for the test below.
    fn reference(s: &str) -> String {
        fn nibble(b: u8) -> Option<u8> {
            match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            }
        }
        let b = s.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                if let (Some(hi), Some(lo)) = (nibble(b[i + 1]), nibble(b[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn edge_cases() {
        assert_eq!(percent_decode_lossy("a%20b%2Fc"), "a b/c");
        assert_eq!(percent_decode_lossy("100%"), "100%");
        assert_eq!(percent_decode_lossy("%zz"), "%zz");
        assert_eq!(percent_decode_lossy("%4"), "%4");
        assert_eq!(percent_decode_lossy("%é"), "%é");
        assert_eq!(percent_decode_lossy("caf%C3%A9"), "café");
        assert_eq!(percent_decode_lossy("%41"), "A");
        assert_eq!(percent_decode_lossy("%+4"), "%+4");
        assert_eq!(percent_decode_lossy("%FF"), "\u{fffd}");
    }

    #[test]
    fn matches_the_replaced_decoder_on_every_short_string() {
        let alphabet = ['%', '4', 'a', 'F', 'g', '+', ' ', 'é', '日'];
        let mut cur = vec![String::new()];
        for _ in 0..5 {
            let mut next = Vec::new();
            for s in &cur {
                assert_eq!(percent_decode_lossy(s), reference(s), "input {s:?}");
                for c in alphabet {
                    next.push(format!("{s}{c}"));
                }
            }
            cur = next;
        }
        for s in &cur {
            assert_eq!(percent_decode_lossy(s), reference(s), "input {s:?}");
        }
    }
}
