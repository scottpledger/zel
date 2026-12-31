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

/// Start of the private-use block carrying raw non-UTF-8 file bytes (`rctx.read()`).
pub const RAW_BYTE_BASE: u32 = 0xF700;

use crate::eval::builtins::universal::{to_int32, value_to_sequence};
use crate::eval::format::str_format;
use crate::types::list::{StarlarkError, StarlarkList};
use crate::types::mutability::Mutability;
use crate::types::value::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

pub fn eval_string_method(
    s: &str,
    method: &str,
    pos_args: &[Value],
    kw_args: &BTreeMap<String, Value>,
) -> Result<Value, StarlarkError> {
    eval_string_method_in(
        s,
        method,
        pos_args,
        kw_args,
        &Mutability::create(),
        crate::semantics::StarlarkSemantics::default().internal_starlark_utf_8_byte_strings,
    )
}

/// Converts raw bytes (a slice of a UTF-8 string, possibly cut inside a character) to a string.
/// Bytes that are not valid UTF-8 become the `RAW_BYTE_BASE + byte` markers `rctx.read()` uses for
/// raw file bytes, which `elems()` maps back to the single byte.
pub fn bytes_to_string(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                out.push_str(valid);
                return out;
            }
            Err(e) => {
                let good = e.valid_up_to();
                out.push_str(std::str::from_utf8(&rest[..good]).unwrap_or_default());
                let bad = e.error_len().unwrap_or(rest.len() - good);
                for &b in &rest[good..good + bad] {
                    out.push(char::from_u32(RAW_BYTE_BASE + u32::from(b)).unwrap_or('\u{fffd}'));
                }
                rest = &rest[good + bad..];
                if rest.is_empty() {
                    return out;
                }
            }
        }
    }
}

pub fn eval_string_method_in(
    s: &str,
    method: &str,
    pos_args: &[Value],
    kw_args: &BTreeMap<String, Value>,
    mutability: &Arc<Mutability>,
    byte_strings: bool,
) -> Result<Value, StarlarkError> {
    match method {
        "capitalize" => {
            let mut chars = s.chars();
            let res = match chars.next() {
                None => String::new(),
                Some(first) => {
                    let mut res = first.to_uppercase().to_string();
                    res.push_str(&chars.as_str().to_lowercase());
                    res
                }
            };
            Ok(Value::String(res))
        }
        "count" => {
            let sub = pos_args
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| StarlarkError("count() requires sub string".to_string()))?;
            if byte_strings {
                let (a, b) = offsets_for_len(s.len(), pos_args.get(1), pos_args.get(2))?;
                let hay = &s.as_bytes()[a..b];
                if sub.is_empty() {
                    return Ok(Value::Int(crate::bigint::BigInt::from_u64(
                        (hay.len() + 1) as u64,
                    )));
                }
                let needle = sub.as_bytes();
                let (mut cnt, mut i) = (0u64, 0usize);
                while let Some(p) = find_bytes(&hay[i..], needle) {
                    cnt += 1;
                    i += p + needle.len();
                }
                return Ok(Value::Int(crate::bigint::BigInt::from_u64(cnt)));
            }
            let slice = get_slice_utf16(s, pos_args.get(1), pos_args.get(2))?;
            if sub.is_empty() {
                Ok(Value::Int(crate::bigint::BigInt::from_u64(
                    (slice.len() + 1) as u64,
                )))
            } else {
                let sub_u16: Vec<u16> = sub.encode_utf16().collect();
                let mut cnt = 0usize;
                let mut i = 0usize;
                while i + sub_u16.len() <= slice.len() {
                    if slice[i..i + sub_u16.len()] == sub_u16[..] {
                        cnt += 1;
                        i += sub_u16.len();
                    } else {
                        i += 1;
                    }
                }
                Ok(Value::Int(crate::bigint::BigInt::from_u64(cnt as u64)))
            }
        }
        "elems" => {
            // Bazel strings are raw byte sequences internally (Latin-1 chars carrying the UTF-8
            // bytes), so `elems()` yields one 1-byte string per UTF-8 byte; code such as
            // aspect_tools_telemetry's `sha1.bzl` relies on `ord(c) < 256` for every element.
            // `U+F700 + byte` marks a raw non-UTF-8 byte (see `rctx.read()`); it maps back to
            // that single byte instead of the marker's own UTF-8 encoding.
            let mut elems: Vec<Value> = Vec::with_capacity(s.len());
            let mut buf = [0u8; 4];
            for ch in s.chars() {
                let cp = ch as u32;
                if (RAW_BYTE_BASE + 0x80..=RAW_BYTE_BASE + 0xFF).contains(&cp) {
                    elems.push(Value::String(
                        char::from((cp - RAW_BYTE_BASE) as u8).to_string(),
                    ));
                } else {
                    for b in ch.encode_utf8(&mut buf).bytes() {
                        elems.push(Value::String(char::from(b).to_string()));
                    }
                }
            }
            let mut list = StarlarkList::new_in(elems, Arc::clone(mutability));
            list.freeze();
            Ok(Value::List(Arc::new(Mutex::new(list))))
        }
        "endswith" => {
            let (start, end) = (pos_args.get(1), pos_args.get(2));
            let byte_slice = if byte_strings {
                let (a, b) = offsets_for_len(s.len(), start, end)?;
                Some(&s.as_bytes()[a..b])
            } else {
                None
            };
            let slice = if byte_slice.is_some() {
                Vec::new()
            } else {
                get_slice_utf16(s, start, end)?
            };
            let ends = |suf: &str| match byte_slice {
                Some(bs) => bs.ends_with(suf.as_bytes()),
                None => slice.ends_with(&suf.encode_utf16().collect::<Vec<u16>>()),
            };
            match pos_args.first() {
                Some(Value::String(suffix)) => Ok(Value::Bool(ends(suffix))),
                Some(Value::Tuple(suffixes)) => {
                    for (i, suf) in suffixes.iter().enumerate() {
                        if !matches!(suf, Value::String(_)) {
                            return Err(StarlarkError(format!(
                                "at index {i} of sub, got element of type {}, want string",
                                suf.type_name()
                            )));
                        }
                    }
                    for suf in suffixes {
                        if ends(suf.as_str().unwrap()) {
                            return Ok(Value::Bool(true));
                        }
                    }
                    Ok(Value::Bool(false))
                }
                _ => Err(StarlarkError(
                    "endswith() suffix must be str or tuple of str".to_string(),
                )),
            }
        }
        "find" => {
            let sub = pos_args
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| StarlarkError("find() requires sub string".to_string()))?;
            if let Some(pos) = find_in_range(
                s,
                sub,
                pos_args.get(1),
                pos_args.get(2),
                false,
                byte_strings,
            )? {
                Ok(Value::Int(crate::bigint::BigInt::from_i64(pos as i64)))
            } else {
                Ok(Value::Int(crate::bigint::BigInt::from_i64(-1)))
            }
        }
        "format" => Ok(Value::String(str_format(s, pos_args, kw_args)?)),
        "index" => {
            let sub = pos_args
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| StarlarkError("index() requires sub string".to_string()))?;
            if let Some(pos) = find_in_range(
                s,
                sub,
                pos_args.get(1),
                pos_args.get(2),
                false,
                byte_strings,
            )? {
                Ok(Value::Int(crate::bigint::BigInt::from_i64(pos as i64)))
            } else {
                Err(StarlarkError("substring not found".to_string()))
            }
        }
        "isalnum" => {
            let b = !s.is_empty() && s.chars().all(char::is_alphanumeric);
            Ok(Value::Bool(b))
        }
        "isalpha" => {
            let b = !s.is_empty() && s.chars().all(|c| c.is_ascii_alphabetic());
            Ok(Value::Bool(b))
        }
        "isdigit" => {
            let b = !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
            Ok(Value::Bool(b))
        }
        "islower" => {
            let has_cased = s.chars().any(|c| c.is_ascii_alphabetic());
            let all_lower = s
                .chars()
                .all(|c| !c.is_ascii_alphabetic() || c.is_ascii_lowercase());
            Ok(Value::Bool(has_cased && all_lower))
        }
        "isspace" => {
            let b = !s.is_empty() && s.chars().all(java_is_whitespace);
            Ok(Value::Bool(b))
        }
        "istitle" => {
            let mut is_title = false;
            let mut prev_cased = false;
            for c in s.chars() {
                if c.is_ascii_alphabetic() {
                    if !prev_cased {
                        if !c.is_ascii_uppercase() {
                            return Ok(Value::Bool(false));
                        }
                        is_title = true;
                    } else if !c.is_ascii_lowercase() {
                        return Ok(Value::Bool(false));
                    }
                    prev_cased = true;
                } else {
                    prev_cased = false;
                }
            }
            Ok(Value::Bool(is_title))
        }
        "isupper" => {
            let has_cased = s.chars().any(|c| c.is_ascii_alphabetic());
            let all_upper = s
                .chars()
                .all(|c| !c.is_ascii_alphabetic() || c.is_ascii_uppercase());
            Ok(Value::Bool(has_cased && all_upper))
        }
        "join" => {
            let Some(arg) = pos_args.first() else {
                return Err(StarlarkError(
                    "join() missing 1 required positional argument: elements".to_string(),
                ));
            };
            if matches!(arg, Value::String(_)) {
                return Err(StarlarkError(
                    "got value of type 'string', want 'iterable'".to_string(),
                ));
            }
            let items = value_to_sequence(arg)?;
            let mut parts = Vec::with_capacity(items.len());
            for (i, item) in items.into_iter().enumerate() {
                match item {
                    Value::String(st) => parts.push(st),
                    other => {
                        return Err(StarlarkError(format!(
                            "expected string for sequence element {i}, got '{}' of type {}",
                            other,
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(Value::String(parts.join(s)))
        }
        "lower" => Ok(Value::String(s.to_ascii_lowercase())),
        "lstrip" => {
            let chars_to_strip = pos_args.first().and_then(|v| v.as_str());
            let res = match chars_to_strip {
                Some(chars) => s.trim_start_matches(|c| chars.contains(c)).to_string(),
                None => s.trim_start_matches(java_is_whitespace).to_string(),
            };
            Ok(Value::String(res))
        }
        "partition" => {
            if pos_args.is_empty() {
                return Err(StarlarkError(
                    "missing 1 required positional argument".to_string(),
                ));
            }
            let sep = match pos_args.first() {
                Some(Value::String(sep)) => sep.as_str(),
                Some(other) => {
                    return Err(StarlarkError(format!(
                        "got value of type '{}', want 'string'",
                        other.type_name()
                    )))
                }
                None => {
                    return Err(StarlarkError(
                        "missing 1 required positional argument".to_string(),
                    ))
                }
            };
            if sep.is_empty() {
                return Err(StarlarkError("empty separator".to_string()));
            }
            let (before, matched, after) = match s.find(sep) {
                Some(idx) => (
                    s[..idx].to_string(),
                    sep.to_string(),
                    s[idx + sep.len()..].to_string(),
                ),
                None => (s.to_string(), String::new(), String::new()),
            };
            Ok(Value::Tuple(vec![
                Value::String(before),
                Value::String(matched),
                Value::String(after),
            ]))
        }
        "removeprefix" => {
            if pos_args.len() > 1 {
                return Err(StarlarkError(format!(
                    "removeprefix() accepts no more than 1 positional argument but got {}",
                    pos_args.len()
                )));
            }
            for k in kw_args.keys() {
                if k != "prefix" {
                    return Err(StarlarkError(format!(
                        "removeprefix() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            if !pos_args.is_empty() && kw_args.contains_key("prefix") {
                return Err(StarlarkError(
                    "removeprefix() got multiple values for parameter 'prefix'".to_string(),
                ));
            }
            let p_val = pos_args
                .first()
                .or_else(|| kw_args.get("prefix"))
                .ok_or_else(|| {
                    StarlarkError(
                        "removeprefix() missing 1 required positional argument: prefix".to_string(),
                    )
                })?;
            let Some(prefix) = p_val.as_str() else {
                return Err(StarlarkError(format!(
                    "in call to removeprefix(), parameter 'prefix' got value of type '{}', want 'string'",
                    p_val.type_name()
                )));
            };
            Ok(Value::String(
                s.strip_prefix(prefix).unwrap_or(s).to_string(),
            ))
        }
        "removesuffix" => {
            if pos_args.len() > 1 {
                return Err(StarlarkError(format!(
                    "removesuffix() accepts no more than 1 positional argument but got {}",
                    pos_args.len()
                )));
            }
            for k in kw_args.keys() {
                if k != "suffix" {
                    return Err(StarlarkError(format!(
                        "removesuffix() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            if !pos_args.is_empty() && kw_args.contains_key("suffix") {
                return Err(StarlarkError(
                    "removesuffix() got multiple values for parameter 'suffix'".to_string(),
                ));
            }
            let s_val = pos_args
                .first()
                .or_else(|| kw_args.get("suffix"))
                .ok_or_else(|| {
                    StarlarkError(
                        "removesuffix() missing 1 required positional argument: suffix".to_string(),
                    )
                })?;
            let Some(suffix) = s_val.as_str() else {
                return Err(StarlarkError(format!(
                    "in call to removesuffix(), parameter 'suffix' got value of type '{}', want 'string'",
                    s_val.type_name()
                )));
            };
            Ok(Value::String(
                s.strip_suffix(suffix).unwrap_or(s).to_string(),
            ))
        }
        "replace" => {
            if !kw_args.is_empty() {
                let k = kw_args.keys().next().unwrap();
                return Err(StarlarkError(format!(
                    "replace() got unexpected keyword argument '{k}'"
                )));
            }
            if pos_args.len() < 2 {
                return Err(StarlarkError(
                    "replace() missing required positional arguments: old, new".to_string(),
                ));
            }
            if pos_args.len() > 3 {
                return Err(StarlarkError(format!(
                    "replace() accepts no more than 3 positional arguments but got {}",
                    pos_args.len()
                )));
            }
            let Some(old) = pos_args[0].as_str() else {
                return Err(StarlarkError(format!(
                    "in call to replace(), parameter 'old' got value of type '{}', want 'string'",
                    pos_args[0].type_name()
                )));
            };
            let Some(new) = pos_args[1].as_str() else {
                return Err(StarlarkError(format!(
                    "in call to replace(), parameter 'new' got value of type '{}', want 'string'",
                    pos_args[1].type_name()
                )));
            };
            let count = match pos_args.get(2) {
                None | Some(Value::None) => -1i32,
                Some(v) => to_int32(v, "count")?,
            };

            if count == 0 {
                return Ok(Value::String(s.to_string()));
            }
            if count < 0 {
                Ok(Value::String(s.replace(old, new)))
            } else {
                Ok(Value::String(s.replacen(old, new, count as usize)))
            }
        }
        "rfind" => {
            let sub = pos_args
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| StarlarkError("rfind() requires sub string".to_string()))?;
            if let Some(pos) =
                find_in_range(s, sub, pos_args.get(1), pos_args.get(2), true, byte_strings)?
            {
                Ok(Value::Int(crate::bigint::BigInt::from_i64(pos as i64)))
            } else {
                Ok(Value::Int(crate::bigint::BigInt::from_i64(-1)))
            }
        }
        "rindex" => {
            let sub = pos_args
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| StarlarkError("rindex() requires sub string".to_string()))?;
            if let Some(pos) =
                find_in_range(s, sub, pos_args.get(1), pos_args.get(2), true, byte_strings)?
            {
                Ok(Value::Int(crate::bigint::BigInt::from_i64(pos as i64)))
            } else {
                Err(StarlarkError("substring not found".to_string()))
            }
        }
        "rpartition" => {
            if pos_args.is_empty() {
                return Err(StarlarkError(
                    "missing 1 required positional argument".to_string(),
                ));
            }
            let sep = match pos_args.first() {
                Some(Value::String(sep)) => sep.as_str(),
                Some(other) => {
                    return Err(StarlarkError(format!(
                        "got value of type '{}', want 'string'",
                        other.type_name()
                    )))
                }
                None => {
                    return Err(StarlarkError(
                        "missing 1 required positional argument".to_string(),
                    ))
                }
            };
            if sep.is_empty() {
                return Err(StarlarkError("empty separator".to_string()));
            }
            let (before, matched, after) = match s.rfind(sep) {
                Some(idx) => (
                    s[..idx].to_string(),
                    sep.to_string(),
                    s[idx + sep.len()..].to_string(),
                ),
                None => (String::new(), String::new(), s.to_string()),
            };
            Ok(Value::Tuple(vec![
                Value::String(before),
                Value::String(matched),
                Value::String(after),
            ]))
        }
        "rsplit" => {
            for k in kw_args.keys() {
                if k != "sep" && k != "maxsplit" {
                    return Err(StarlarkError(format!(
                        "rsplit() got unexpected keyword argument: {k}"
                    )));
                }
            }
            if !pos_args.is_empty() && kw_args.contains_key("sep") {
                return Err(StarlarkError(
                    "rsplit() got multiple values for parameter 'sep'".to_string(),
                ));
            }
            if pos_args.len() > 1 && kw_args.contains_key("maxsplit") {
                return Err(StarlarkError(
                    "rsplit() got multiple values for parameter 'maxsplit'".to_string(),
                ));
            }
            let sep_val = pos_args
                .first()
                .or_else(|| kw_args.get("sep"))
                .ok_or_else(|| {
                    StarlarkError(
                        "rsplit() missing 1 required positional argument: sep".to_string(),
                    )
                })?;
            let sep = match sep_val {
                Value::String(sep) => sep.as_str(),
                other => {
                    return Err(StarlarkError(format!(
                    "in call to rsplit(), parameter 'sep' got value of type '{}', want 'string'",
                    other.type_name()
                )))
                }
            };
            if sep.is_empty() {
                return Err(StarlarkError("Empty separator".to_string()));
            }
            let maxsplit_val = pos_args.get(1).or_else(|| kw_args.get("maxsplit"));
            let maxsplit = match maxsplit_val {
                None => -1i64,
                Some(v) => to_int32(v, "maxsplit")? as i64,
            };

            let mut parts: Vec<String> = Vec::new();
            let mut end = s.len();
            let mut rem = maxsplit;
            loop {
                if rem == 0 {
                    parts.push(s[..end].to_string());
                    break;
                }
                if let Some(start) = s[..end].rfind(sep) {
                    parts.push(s[start + sep.len()..end].to_string());
                    end = start;
                    rem -= 1;
                } else {
                    parts.push(s[..end].to_string());
                    break;
                }
            }
            parts.reverse();
            Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                parts.into_iter().map(Value::String).collect(),
                Arc::clone(mutability),
            )))))
        }
        "rstrip" => {
            let chars_to_strip = pos_args.first().and_then(|v| v.as_str());
            let res = match chars_to_strip {
                Some(chars) => s.trim_end_matches(|c| chars.contains(c)).to_string(),
                None => s.trim_end_matches(java_is_whitespace).to_string(),
            };
            Ok(Value::String(res))
        }
        "split" => {
            for k in kw_args.keys() {
                if k != "sep" && k != "maxsplit" {
                    return Err(StarlarkError(format!(
                        "split() got unexpected keyword argument: {k}"
                    )));
                }
            }
            if !pos_args.is_empty() && kw_args.contains_key("sep") {
                return Err(StarlarkError(
                    "split() got multiple values for parameter 'sep'".to_string(),
                ));
            }
            if pos_args.len() > 1 && kw_args.contains_key("maxsplit") {
                return Err(StarlarkError(
                    "split() got multiple values for parameter 'maxsplit'".to_string(),
                ));
            }
            let sep_val = pos_args
                .first()
                .or_else(|| kw_args.get("sep"))
                .ok_or_else(|| {
                    StarlarkError("split() missing 1 required positional argument: sep".to_string())
                })?;
            let sep = match sep_val {
                Value::String(sep) => sep.as_str(),
                other => {
                    return Err(StarlarkError(format!(
                        "in call to split(), parameter 'sep' got value of type '{}', want 'string'",
                        other.type_name()
                    )))
                }
            };
            if sep.is_empty() {
                return Err(StarlarkError("Empty separator".to_string()));
            }
            let maxsplit_val = pos_args.get(1).or_else(|| kw_args.get("maxsplit"));
            let maxsplit = match maxsplit_val {
                None => -1i64,
                Some(v) => to_int32(v, "maxsplit")? as i64,
            };

            let mut parts: Vec<String> = Vec::new();
            let mut start = 0usize;
            let mut rem = maxsplit;
            loop {
                if rem == 0 {
                    parts.push(s[start..].to_string());
                    break;
                }
                if let Some(rel) = s[start..].find(sep) {
                    parts.push(s[start..start + rel].to_string());
                    start = start + rel + sep.len();
                    rem -= 1;
                } else {
                    parts.push(s[start..].to_string());
                    break;
                }
            }
            Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                parts.into_iter().map(Value::String).collect(),
                Arc::clone(mutability),
            )))))
        }
        "splitlines" => {
            if pos_args.len() > 1 {
                return Err(StarlarkError(format!(
                    "splitlines() accepts no more than 1 positional argument but got {}",
                    pos_args.len()
                )));
            }
            for k in kw_args.keys() {
                if k != "keepends" {
                    return Err(StarlarkError(format!(
                        "splitlines() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            if !pos_args.is_empty() && kw_args.contains_key("keepends") {
                return Err(StarlarkError(
                    "splitlines() got multiple values for parameter 'keepends'".to_string(),
                ));
            }
            let keepends = match pos_args.first().or_else(|| kw_args.get("keepends")) {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(other) => {
                    return Err(StarlarkError(format!(
                        "in call to splitlines(), parameter 'keepends' got value of type '{}', want 'bool'",
                        other.type_name()
                    )));
                }
            };
            let mut lines = Vec::new();
            let mut start = 0;
            let bytes = s.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'\n' {
                    let end = if keepends { i + 1 } else { i };
                    lines.push(s[start..end].to_string());
                    start = i + 1;
                } else if bytes[i] == b'\r' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                        let end = if keepends { i + 2 } else { i };
                        lines.push(s[start..end].to_string());
                        start = i + 2;
                        i += 1;
                    } else {
                        let end = if keepends { i + 1 } else { i };
                        lines.push(s[start..end].to_string());
                        start = i + 1;
                    }
                }
                i += 1;
            }
            if start < bytes.len() {
                lines.push(s[start..].to_string());
            }
            Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                lines.into_iter().map(Value::String).collect(),
                Arc::clone(mutability),
            )))))
        }
        "startswith" => {
            let (start, end) = (pos_args.get(1), pos_args.get(2));
            let byte_slice = if byte_strings {
                let (a, b) = offsets_for_len(s.len(), start, end)?;
                Some(&s.as_bytes()[a..b])
            } else {
                None
            };
            let slice = if byte_slice.is_some() {
                Vec::new()
            } else {
                get_slice_utf16(s, start, end)?
            };
            let starts = |pre: &str| match byte_slice {
                Some(bs) => bs.starts_with(pre.as_bytes()),
                None => slice.starts_with(&pre.encode_utf16().collect::<Vec<u16>>()),
            };
            match pos_args.first() {
                Some(Value::String(prefix)) => Ok(Value::Bool(starts(prefix))),
                Some(Value::Tuple(prefixes)) => {
                    for (i, pre) in prefixes.iter().enumerate() {
                        if !matches!(pre, Value::String(_)) {
                            return Err(StarlarkError(format!(
                                "at index {i} of sub, got element of type {}, want string",
                                pre.type_name()
                            )));
                        }
                    }
                    for pre in prefixes {
                        if starts(pre.as_str().unwrap()) {
                            return Ok(Value::Bool(true));
                        }
                    }
                    Ok(Value::Bool(false))
                }
                _ => Err(StarlarkError(
                    "startswith() prefix must be str or tuple of str".to_string(),
                )),
            }
        }
        "strip" => {
            let chars_to_strip = pos_args.first().and_then(|v| v.as_str());
            let res = match chars_to_strip {
                Some(chars) => s.trim_matches(|c| chars.contains(c)).to_string(),
                None => s.trim_matches(java_is_whitespace).to_string(),
            };
            Ok(Value::String(res))
        }
        "title" => {
            let mut out = String::new();
            let mut prev_letter = false;
            for c in s.chars() {
                if c.is_alphabetic() {
                    if !prev_letter {
                        out.extend(c.to_uppercase());
                    } else {
                        out.extend(c.to_lowercase());
                    }
                    prev_letter = true;
                } else {
                    out.push(c);
                    prev_letter = false;
                }
            }
            Ok(Value::String(out))
        }
        "upper" => Ok(Value::String(s.to_ascii_uppercase())),
        _ => Err(StarlarkError(format!(
            "'string' value has no field or method '{method}'"
        ))),
    }
}

/// `Character.isWhitespace` (Java), which Bazel uses for `isspace()` and default `strip()`.
fn java_is_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | '\u{1C}'..='\u{1F}'
            | ' ' | '\u{1680}' | '\u{2000}'..='\u{2006}' | '\u{2008}'..='\u{200A}'
            | '\u{2028}' | '\u{2029}' | '\u{205F}' | '\u{3000}'
    )
}

fn get_offsets_utf16(
    s: &str,
    start_val: Option<&Value>,
    end_val: Option<&Value>,
) -> Result<(usize, usize), StarlarkError> {
    offsets_for_len(utf16_len(s), start_val, end_val)
}

/// [`get_offsets_utf16`] for a string whose UTF-16 length is already known.
fn offsets_for_len(
    utf16_len: usize,
    start_val: Option<&Value>,
    end_val: Option<&Value>,
) -> Result<(usize, usize), StarlarkError> {
    let len = utf16_len as i64;
    let s_idx = match start_val {
        None | Some(Value::None) => 0usize,
        Some(v) => {
            let i = to_int32(v, "start")? as i64;
            if i < 0 {
                (len + i).max(0) as usize
            } else {
                i.min(len) as usize
            }
        }
    };
    let e_idx = match end_val {
        None | Some(Value::None) => len as usize,
        Some(v) => {
            let i = to_int32(v, "end")? as i64;
            if i < 0 {
                (len + i).max(0) as usize
            } else {
                i.min(len) as usize
            }
        }
    };
    Ok((s_idx.min(e_idx), e_idx))
}

fn get_slice_utf16(
    s: &str,
    start_val: Option<&Value>,
    end_val: Option<&Value>,
) -> Result<Vec<u16>, StarlarkError> {
    let (s_idx, e_idx) = get_offsets_utf16(s, start_val, end_val)?;
    if s_idx >= e_idx {
        return Ok(Vec::new());
    }
    if s.is_ascii() {
        return Ok(s.as_bytes()[s_idx..e_idx]
            .iter()
            .map(|&b| u16::from(b))
            .collect());
    }
    let units: Vec<u16> = s.encode_utf16().collect();
    Ok(units[s_idx..e_idx].to_vec())
}

/// `find`/`rfind` core. For ASCII receivers UTF-16 offsets equal byte offsets,
/// so search the byte slice directly instead of re-encoding the whole string on
/// every call (which made `while s.find(x, pos) >= 0` loops quadratic).
fn find_in_range(
    s: &str,
    sub: &str,
    start_val: Option<&Value>,
    end_val: Option<&Value>,
    reverse: bool,
    byte_strings: bool,
) -> Result<Option<usize>, StarlarkError> {
    if byte_strings {
        return find_in_range_bytes(s, sub, start_val, end_val, reverse);
    }
    // One ASCII scan per call (it is the only O(n) step on the ASCII path).
    let ascii = s.is_ascii();
    let (start_idx, e_idx) = offsets_for_len(
        if ascii {
            s.len()
        } else {
            s.chars().map(char::len_utf16).sum()
        },
        start_val,
        end_val,
    )?;
    if sub.is_empty() {
        // An empty needle matches at every UTF-16 offset (even inside a surrogate pair).
        return Ok(Some(if reverse { e_idx } else { start_idx }));
    }
    if ascii {
        let slice = if start_idx >= e_idx {
            ""
        } else {
            &s[start_idx..e_idx]
        };
        let pos = if reverse {
            slice.rfind(sub)
        } else {
            slice.find(sub)
        };
        return Ok(pos.map(|p| start_idx + p));
    }
    // Non-ASCII: convert UTF-16 offsets to byte offsets by scanning (no allocation), search the byte
    // slice, and convert the hit back. A UTF-16 offset inside a surrogate pair cannot start or end a
    // match, so the start rounds up and the end rounds down to a char boundary.
    let (base, slice) = if start_idx >= e_idx {
        (start_idx, "")
    } else {
        let (b0, u0) = boundary_at_or_after(s, start_idx);
        let (b1, _) = boundary_at_or_before(s, e_idx);
        (u0, if b0 < b1 { &s[b0..b1] } else { "" })
    };
    let pos = if reverse {
        slice.rfind(sub)
    } else {
        slice.find(sub)
    };
    Ok(pos.map(|p| base + utf16_len(&slice[..p])))
}

/// Position of the first occurrence of `needle` in `hay` (plain byte search).
fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > hay.len() {
        return None;
    }
    let first = needle[0];
    let mut from = 0usize;
    let last_start = hay.len() - needle.len();
    while from <= last_start {
        let p = hay[from..=last_start].iter().position(|&b| b == first)?;
        let at = from + p;
        if &hay[at..at + needle.len()] == needle {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

/// `find`/`rfind` with UTF-8 byte offsets (`--internal_starlark_utf_8_byte_strings`, Bazel's
/// default): offsets are byte offsets into `s`, so a call costs the search, not the string length.
fn find_in_range_bytes(
    s: &str,
    sub: &str,
    start_val: Option<&Value>,
    end_val: Option<&Value>,
    reverse: bool,
) -> Result<Option<usize>, StarlarkError> {
    let (start_idx, e_idx) = offsets_for_len(s.len(), start_val, end_val)?;
    if sub.is_empty() {
        return Ok(Some(if reverse { e_idx } else { start_idx }));
    }
    if start_idx >= e_idx {
        return Ok(None);
    }
    // A match starts and ends on character boundaries (`sub` is valid UTF-8), so round the range
    // inward and let `str` search the aligned part.
    let mut b0 = start_idx;
    while b0 < e_idx && !s.is_char_boundary(b0) {
        b0 += 1;
    }
    let mut b1 = e_idx;
    while b1 > b0 && !s.is_char_boundary(b1) {
        b1 -= 1;
    }
    if b0 >= b1 {
        return Ok(None);
    }
    let slice = &s[b0..b1];
    let pos = if reverse {
        slice.rfind(sub)
    } else {
        slice.find(sub)
    };
    Ok(pos.map(|p| b0 + p))
}

/// Length of `s` in UTF-16 code units, without allocating.
fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().map(char::len_utf16).sum()
    }
}

/// `(byte offset, UTF-16 offset)` of the first char boundary at or after UTF-16 offset `idx`.
fn boundary_at_or_after(s: &str, idx: usize) -> (usize, usize) {
    let mut units = 0;
    for (b, c) in s.char_indices() {
        if units >= idx {
            return (b, units);
        }
        units += c.len_utf16();
    }
    (s.len(), units)
}

/// `(byte offset, UTF-16 offset)` of the last char boundary at or before UTF-16 offset `idx`.
fn boundary_at_or_before(s: &str, idx: usize) -> (usize, usize) {
    let mut units = 0;
    for (b, c) in s.char_indices() {
        let next = units + c.len_utf16();
        if next > idx {
            return (b, units);
        }
        units = next;
    }
    (s.len(), units)
}
