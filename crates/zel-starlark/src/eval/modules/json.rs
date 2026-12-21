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

use crate::bigint::BigInt;
use crate::types::dict::StarlarkDict;
use crate::types::list::{StarlarkError, StarlarkList};
use crate::types::value::{format_float, Value};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

pub fn json_encode(x: &Value) -> Result<String, StarlarkError> {
    json_encode_with_host(x, &mut |_, _| Ok(None))
}

pub type HostStructResolver<'a> =
    &'a mut dyn FnMut(&str, &str) -> Result<Option<Value>, StarlarkError>;

pub fn json_encode_with_host(
    x: &Value,
    resolve_host: HostStructResolver<'_>,
) -> Result<String, StarlarkError> {
    let mut out = String::new();
    encode_val(x, &mut out, 0, resolve_host)?;
    Ok(out)
}

fn encode_val(
    x: &Value,
    out: &mut String,
    depth: usize,
    resolve_host: HostStructResolver<'_>,
) -> Result<(), StarlarkError> {
    if depth > 500 {
        return Err(StarlarkError("nesting depth limit exceeded".to_string()));
    }
    match x {
        Value::None => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Int(i) => out.push_str(&i.to_string()),
        Value::Float(f) => {
            if f.is_nan() || f.is_infinite() {
                return Err(StarlarkError(format!(
                    "cannot encode non-finite float {}",
                    format_float(*f)
                )));
            }
            out.push_str(&format_float(*f));
        }
        Value::String(s) => append_quoted_json(s, out),
        Value::List(l) => {
            out.push('[');
            let elems = l.lock().unwrap().elements.clone();
            for (i, elem) in elems.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                encode_val(elem, out, depth + 1, resolve_host)
                    .map_err(|e| StarlarkError(format!("at list index {i}: {}", e.0)))?;
            }
            out.push(']');
        }
        Value::Tuple(items) => {
            out.push('[');
            for (i, elem) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                encode_val(elem, out, depth + 1, resolve_host)
                    .map_err(|e| StarlarkError(format!("at tuple index {i}: {}", e.0)))?;
            }
            out.push(']');
        }
        Value::Range(r) => {
            out.push('[');
            for (i, val) in r.to_vec().iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&val.to_string());
            }
            out.push(']');
        }
        Value::Set(s) => {
            out.push('[');
            let elems = s.lock().unwrap().elements.clone();
            for (i, elem) in elems.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                encode_val(elem, out, depth + 1, resolve_host)?;
            }
            out.push(']');
        }
        Value::Dict(d) => {
            let entries = d.lock().unwrap().entries.clone();
            // Validate all keys are strings
            for (k, _) in &entries {
                if !matches!(k, Value::String(_)) {
                    return Err(StarlarkError(format!(
                        "dict has {} key, want string",
                        k.type_name()
                    )));
                }
            }
            // Sort keys lexicographically for determinism
            let mut sorted_entries = entries;
            sorted_entries.sort_by(|(k1, _), (k2, _)| {
                k1.as_str().unwrap_or("").cmp(k2.as_str().unwrap_or(""))
            });

            out.push('{');
            for (i, (k, v)) in sorted_entries.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                append_quoted_json(k.as_str().unwrap(), out);
                out.push(':');
                encode_val(v, out, depth + 1, resolve_host).map_err(|e| {
                    StarlarkError(format!("in dict key {:?}: {}", k.as_str().unwrap(), e.0))
                })?;
            }
            out.push('}');
        }
        Value::Struct(s) => {
            out.push('{');
            for (i, (k, v)) in s.visible_fields().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                append_quoted_json(k, out);
                out.push(':');
                encode_val(v, out, depth + 1, resolve_host)
                    .map_err(|e| StarlarkError(format!("in struct field .{k}: {}", e.0)))?;
            }
            out.push('}');
        }
        Value::ProviderInstance { fields, .. } => {
            out.push('{');
            for (i, (k, v)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                append_quoted_json(k, out);
                out.push(':');
                encode_val(v, out, depth + 1, resolve_host)
                    .map_err(|e| StarlarkError(format!("in struct field .{k}: {}", e.0)))?;
            }
            out.push('}');
        }
        Value::Host(k, id) => {
            if let Some(encodable) = resolve_host(k, id)? {
                encode_val(&encodable, out, depth + 1, resolve_host)?;
            } else {
                return Err(StarlarkError(format!(
                    "cannot encode {} as JSON",
                    x.type_name()
                )));
            }
        }
        other => {
            return Err(StarlarkError(format!(
                "cannot encode {} as JSON",
                other.type_name()
            )));
        }
    }
    Ok(())
}

fn append_quoted_json(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

pub fn json_decode(s: &str, default: Option<Value>) -> Result<Value, StarlarkError> {
    match JsonDecoder::new(s).decode() {
        Ok(v) => Ok(v),
        Err(e) => {
            if let Some(def) = default {
                Ok(def)
            } else {
                Err(e)
            }
        }
    }
}

pub fn json_indent(s: &str, prefix: &str, indent: &str) -> Result<String, StarlarkError> {
    // Validate input JSON first (stopping after one top-level value if trailing whitespace only,
    // or matching Bazel's single-value scanner).
    let mut validator = JsonDecoder::new(s);
    validator.skip_ws();
    let _ = validator.parse_value()?;
    let end_char_idx = validator.pos;

    let mut out = String::new();
    let chars: Vec<char> = s.chars().take(end_char_idx).collect();
    let mut i = 0;
    while i < chars.len() && matches!(chars[i], ' ' | '\t' | '\n' | '\r') {
        i += 1;
    }
    let mut depth = 0usize;
    let mut in_str = false;

    while i < chars.len() {
        let c = chars[i];
        if in_str {
            if c == '\\' {
                out.push(c);
                if i + 1 < chars.len() {
                    i += 1;
                    let esc = chars[i];
                    out.push(esc);
                    if esc == 'u' {
                        for _ in 0..4 {
                            if i + 1 < chars.len() {
                                i += 1;
                                out.push(chars[i]);
                            }
                        }
                    }
                }
            } else if c == '"' {
                in_str = false;
                out.push(c);
            } else {
                out.push(c);
            }
            i += 1;
            continue;
        }

        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '{' | '[' => {
                out.push(c);
                let mut next_idx = i + 1;
                while next_idx < chars.len() && matches!(chars[next_idx], ' ' | '\t' | '\n' | '\r')
                {
                    next_idx += 1;
                }
                if next_idx < chars.len()
                    && ((c == '{' && chars[next_idx] == '}')
                        || (c == '[' && chars[next_idx] == ']'))
                {
                    i = next_idx;
                    out.push(chars[i]);
                } else {
                    depth += 1;
                    out.push('\n');
                    out.push_str(prefix);
                    for _ in 0..depth {
                        out.push_str(indent);
                    }
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                out.push('\n');
                out.push_str(prefix);
                for _ in 0..depth {
                    out.push_str(indent);
                }
                out.push(c);
            }
            ':' => {
                out.push(':');
                out.push(' ');
            }
            ',' => {
                out.push(',');
                out.push('\n');
                out.push_str(prefix);
                for _ in 0..depth {
                    out.push_str(indent);
                }
            }
            ' ' | '\t' | '\n' | '\r' => {}
            other => out.push(other),
        }
        i += 1;
    }
    Ok(out)
}

/// Maximum container nesting accepted by `json.decode`.
const MAX_JSON_DEPTH: usize = 1000;

struct JsonDecoder {
    chars: Vec<char>,
    pos: usize,
    depth: usize,
}

impl JsonDecoder {
    fn new(src: &str) -> Self {
        Self {
            chars: src.chars().collect(),
            pos: 0,
            depth: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.chars.len()
            && matches!(self.chars[self.pos], ' ' | '\t' | '\r' | '\n')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek();
        if self.pos < self.chars.len() {
            self.pos += 1;
        }
        c
    }

    fn decode(&mut self) -> Result<Value, StarlarkError> {
        self.skip_ws();
        let val = self.parse_value()?;
        self.skip_ws();
        if self.pos < self.chars.len() {
            return Err(StarlarkError(
                "unexpected trailing data in JSON".to_string(),
            ));
        }
        Ok(val)
    }

    fn parse_value(&mut self) -> Result<Value, StarlarkError> {
        self.skip_ws();
        let c = self
            .peek()
            .ok_or_else(|| StarlarkError("unexpected end of JSON".to_string()))?;
        match c {
            'n' => self.parse_literal("null", Value::None),
            't' => self.parse_literal("true", Value::Bool(true)),
            'f' => self.parse_literal("false", Value::Bool(false)),
            '"' => Ok(Value::String(self.parse_string()?)),
            '[' => {
                self.enter()?;
                let r = self.parse_array();
                self.depth -= 1;
                r
            }
            '{' => {
                self.enter()?;
                let r = self.parse_object();
                self.depth -= 1;
                r
            }
            '-' | '0'..='9' => self.parse_number(),
            other => Err(StarlarkError(format!(
                "unexpected character '{other}' in JSON"
            ))),
        }
    }

    fn parse_literal(&mut self, expected: &str, val: Value) -> Result<Value, StarlarkError> {
        for ch in expected.chars() {
            if self.next() != Some(ch) {
                return Err(StarlarkError(format!("expected '{expected}' in JSON")));
            }
        }
        Ok(val)
    }

    fn parse_string(&mut self) -> Result<String, StarlarkError> {
        self.next(); // consume opening quote '"'
        let mut out = String::new();
        while let Some(c) = self.next() {
            if c == '"' {
                return Ok(out);
            }
            if c == '\\' {
                let esc = self
                    .next()
                    .ok_or_else(|| StarlarkError("incomplete escape in JSON string".to_string()))?;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\x08'),
                    'f' => out.push('\x0c'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let mut hex = String::new();
                        for _ in 0..4 {
                            hex.push(self.next().ok_or_else(|| {
                                StarlarkError("incomplete \\uXXXX escape".to_string())
                            })?);
                        }
                        let code = u32::from_str_radix(&hex, 16).map_err(|_| {
                            StarlarkError(format!("invalid hex in \\u escape: {hex}"))
                        })?;

                        // Check for surrogate pairs: if high surrogate \uD800..\uDBFF
                        if (0xD800..=0xDBFF).contains(&code)
                            && self.peek() == Some('\\')
                            && self.chars.get(self.pos + 1) == Some(&'u')
                        {
                            self.pos += 2; // consume \u
                            let mut hex2 = String::new();
                            for _ in 0..4 {
                                hex2.push(self.next().ok_or_else(|| {
                                    StarlarkError("incomplete \\uXXXX escape".to_string())
                                })?);
                            }
                            let code2 = u32::from_str_radix(&hex2, 16).map_err(|_| {
                                StarlarkError(format!("invalid hex in \\u escape: {hex2}"))
                            })?;
                            if (0xDC00..=0xDFFF).contains(&code2) {
                                let full = 0x10000 + (((code - 0xD800) << 10) | (code2 - 0xDC00));
                                out.push(char::from_u32(full).unwrap_or('\u{FFFD}'));
                                continue;
                            } else {
                                out.push('\u{FFFD}');
                                out.push(char::from_u32(code2).unwrap_or('\u{FFFD}'));
                                continue;
                            }
                        }
                        out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                    }
                    other => {
                        return Err(StarlarkError(format!("invalid escape '\\{other}' in JSON")));
                    }
                }
            } else if (c as u32) <= 0x1F {
                return Err(StarlarkError(format!(
                    "invalid control character U+{:04X} in JSON string",
                    c as u32
                )));
            } else {
                out.push(c);
            }
        }
        Err(StarlarkError("unclosed string literal in JSON".to_string()))
    }

    fn parse_number(&mut self) -> Result<Value, StarlarkError> {
        // RFC 8259: -? (0 | [1-9][0-9]*) (. [0-9]+)? ([eE] [+-]? [0-9]+)?
        let start = self.pos;
        let mut is_float = false;
        if self.peek() == Some('-') {
            self.next();
        }
        match self.peek() {
            Some('0') => {
                self.next();
            }
            Some('1'..='9') => {
                while matches!(self.peek(), Some('0'..='9')) {
                    self.next();
                }
            }
            _ => {
                return Err(StarlarkError("invalid number in JSON".to_string()));
            }
        }
        if self.peek() == Some('.') {
            is_float = true;
            self.next();
            if !matches!(self.peek(), Some('0'..='9')) {
                return Err(StarlarkError(
                    "invalid number in JSON: digit required after '.'".to_string(),
                ));
            }
            while matches!(self.peek(), Some('0'..='9')) {
                self.next();
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            is_float = true;
            self.next();
            if matches!(self.peek(), Some('+' | '-')) {
                self.next();
            }
            if !matches!(self.peek(), Some('0'..='9')) {
                return Err(StarlarkError(
                    "invalid number in JSON: digit required in exponent".to_string(),
                ));
            }
            while matches!(self.peek(), Some('0'..='9')) {
                self.next();
            }
        }
        let num_str: String = self.chars[start..self.pos].iter().collect();

        if is_float {
            let f = num_str
                .parse::<f64>()
                .map_err(|e| StarlarkError(format!("invalid float in JSON '{num_str}': {e}")))?;
            Ok(Value::Float(f))
        } else {
            let bi = BigInt::from_str_radix(&num_str, 10)
                .map_err(|e| StarlarkError(format!("invalid integer in JSON '{num_str}': {e}")))?;
            Ok(Value::Int(bi))
        }
    }

    fn enter(&mut self) -> Result<(), StarlarkError> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err(StarlarkError(format!(
                "JSON nesting exceeds maximum depth of {MAX_JSON_DEPTH}"
            )));
        }
        Ok(())
    }

    fn parse_array(&mut self) -> Result<Value, StarlarkError> {
        self.next(); // consume '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(']') {
            self.next();
            return Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new(items)))));
        }
        loop {
            let item = self.parse_value()?;
            items.push(item);
            self.skip_ws();
            match self.peek() {
                Some(',') => {
                    self.next();
                }
                Some(']') => {
                    self.next();
                    break;
                }
                _ => {
                    return Err(StarlarkError(
                        "expected ',' or ']' in JSON array".to_string(),
                    ))
                }
            }
        }
        Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new(items)))))
    }

    fn parse_object(&mut self) -> Result<Value, StarlarkError> {
        self.next(); // consume '{'
        self.skip_ws();
        let mut dict = StarlarkDict::new();
        if self.peek() == Some('}') {
            self.next();
            return Ok(Value::Dict(Arc::new(Mutex::new(dict))));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some('"') {
                return Err(StarlarkError(
                    "expected string key in JSON object".to_string(),
                ));
            }
            let key = Value::String(self.parse_string()?);
            self.skip_ws();
            if self.next() != Some(':') {
                return Err(StarlarkError(
                    "expected ':' after key in JSON object".to_string(),
                ));
            }
            let val = self.parse_value()?;
            let _ = dict.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(',') => {
                    self.next();
                }
                Some('}') => {
                    self.next();
                    break;
                }
                _ => {
                    return Err(StarlarkError(
                        "expected ',' or '}' in JSON object".to_string(),
                    ))
                }
            }
        }
        Ok(Value::Dict(Arc::new(Mutex::new(dict))))
    }
}
