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

use crate::java_regex::Regex;

/// `RegexFilter`: inclusion/exclusion regexes matched with `java.util.regex.Matcher.find()`
/// over an atomic-group union `(?:(?>pat_a)|(?>pat_b)|...)`.
#[derive(Debug, Clone)]
pub struct RegexFilter {
    inclusion: Option<Regex>,
    exclusion: Option<Regex>,
    pub original: String,
    /// Canonical identity (sorted, deduped patterns) used for filter equality.
    identity: (Vec<String>, Vec<String>),
}

impl RegexFilter {
    /// `RegexFilterConverter.convert`.
    pub fn convert(input: &str) -> Result<Self, String> {
        if input.starts_with("--") {
            return Err(format!(
                "Failed to build filter: value looks like another flag ({input}). Either escape the value with \"\\-\\-\", or pass an explicit value to the flag."
            ));
        }
        let (mut inc, mut exc) = (Vec::new(), Vec::new());
        // `input.split("(?<!\\\\),")`: split on ',' not preceded by '\', dropping trailing empty strings.
        let mut pieces = Vec::new();
        let mut cur = String::new();
        let chars: Vec<char> = input.chars().collect();
        for (i, &c) in chars.iter().enumerate() {
            if c == ',' && !(i > 0 && chars[i - 1] == '\\') {
                pieces.push(std::mem::take(&mut cur));
            } else {
                cur.push(c);
            }
        }
        pieces.push(cur);
        while pieces.len() > 1 && pieces.last().is_some_and(std::string::String::is_empty) {
            pieces.pop();
        }
        for p in pieces {
            let mut p = p.replace("\\,", ",");
            let excluded = p.starts_with('-');
            if excluded || p.starts_with('+') {
                p.remove(0);
            }
            if !p.is_empty() {
                (if excluded { &mut exc } else { &mut inc }).push(p);
            }
        }
        let compile_union = |mut v: Vec<String>| -> Result<(Vec<String>, Option<Regex>), String> {
            v.sort();
            v.dedup();
            if v.is_empty() {
                return Ok((v, None));
            }
            let combined = format!("(?:(?>{}))", v.join(")|(?>"));
            let r = Regex::new(&combined)
                .map_err(|e| format!("Failed to build valid regular expression: {e}"))?;
            Ok((v, Some(r)))
        };
        let (inc_id, inclusion) = compile_union(inc)?;
        let (exc_id, exclusion) = compile_union(exc)?;
        Ok(Self {
            inclusion,
            exclusion,
            original: input.to_string(),
            identity: (inc_id, exc_id),
        })
    }

    /// `isIncluded`: not matching any exclusion and matching some inclusion (if any).
    pub fn is_included(&self, value: &str) -> bool {
        if let Some(ex) = &self.exclusion {
            if ex.find(value).is_some() {
                return false;
            }
        }
        match &self.inclusion {
            None => true,
            Some(inc) => inc.find(value).is_some(),
        }
    }
}

impl PartialEq for RegexFilter {
    fn eq(&self, o: &Self) -> bool {
        self.identity == o.identity
    }
}
