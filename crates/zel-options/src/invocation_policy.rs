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

//! Invocation policy definition, decoding (text and binary proto), and enforcement.
//! Mirrors `src/main/protobuf/invocation_policy.proto` and `InvocationPolicyEnforcer.java`.

use crate::error::OptionsParsingError;
use crate::rc::get_command_ancestry;
use std::fmt::Write as _;
use zel_proto::wire;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetValueBehavior {
    Undefined = 0,
    AllowOverrides = 1,
    Append = 2,
    FinalValueIgnoreOverrides = 3,
    FinalValueThrowOnOverride = 4,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetValue {
    pub flag_values: Vec<String>,
    pub behavior: SetValueBehavior,
    /// Whether `behavior` was explicitly present (proto2 field presence; `behavior: UNDEFINED` is echoed).
    pub behavior_set: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UseDefault;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplacementValue {
    NewValue(String),
    UseDefault,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisallowValues {
    pub disallowed_values: Vec<String>,
    pub replacement: Option<ReplacementValue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowValues {
    pub allowed_values: Vec<String>,
    pub replacement: Option<ReplacementValue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyOperation {
    SetValue(SetValue),
    UseDefault(UseDefault),
    DisallowValues(DisallowValues),
    AllowValues(AllowValues),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlagPolicy {
    pub flag_name: String,
    pub commands: Vec<String>,
    pub operation: Option<PolicyOperation>,
    pub custom_error_message: Option<String>,
}

/// `strategy_policy.proto` `StrategiesForMnemonic`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StrategiesForMnemonic {
    pub mnemonic: String,
    pub strategies: Vec<String>,
}

/// `strategy_policy.proto` `MnemonicPolicy`. The default (empty) instance allows every strategy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MnemonicPolicy {
    pub default_allowlist: Vec<String>,
    pub strategy_allowlist: Vec<StrategiesForMnemonic>,
}

impl MnemonicPolicy {
    /// `SpawnStrategyPolicy.create(...).apply(mnemonic, strategies)`: keeps only the strategies the
    /// policy allows for `mnemonic`. An empty policy allows everything.
    pub fn apply(&self, mnemonic: &str, strategies: &[String]) -> Vec<String> {
        if *self == MnemonicPolicy::default() {
            return strategies.to_vec();
        }
        // `buildKeepingLast`: the last entry for a mnemonic wins.
        let allowed: &[String] = self
            .strategy_allowlist
            .iter()
            .rev()
            .find(|e| e.mnemonic == mnemonic)
            .map(|e| e.strategies.as_slice())
            .unwrap_or(&self.default_allowlist);
        strategies
            .iter()
            .filter(|s| allowed.contains(s))
            .cloned()
            .collect()
    }

    /// `SpawnStrategyPolicy.apply(strategies)`: filters by the default allowlist.
    pub fn apply_default(&self, strategies: &[String]) -> Vec<String> {
        if *self == MnemonicPolicy::default() {
            return strategies.to_vec();
        }
        strategies
            .iter()
            .filter(|s| self.default_allowlist.contains(s))
            .cloned()
            .collect()
    }
}

/// `strategy_policy.proto` `StrategyPolicy` (`InvocationPolicy.strategy_policy`, field 2).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StrategyPolicy {
    pub mnemonic_policy: MnemonicPolicy,
    pub dynamic_remote_policy: MnemonicPolicy,
    pub dynamic_local_policy: MnemonicPolicy,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InvocationPolicy {
    pub flag_policies: Vec<FlagPolicy>,
    pub strategy_policy: StrategyPolicy,
}

impl InvocationPolicy {
    /// `InvocationPolicyParser.parsePolicy`: a strictly padded base64 string is decoded as a binary
    /// proto (and must then be a valid message); anything that is not valid base64 is parsed as
    /// text format.
    pub fn parse(input: &str) -> Result<Self, OptionsParsingError> {
        if input.is_empty() {
            return Ok(Self::default());
        }
        let malformed =
            || OptionsParsingError::new(format!("Malformed value of --invocation_policy: {input}"));
        match base64_decode_strict(input) {
            Ok(bytes) => decode_binary_invocation_policy(&bytes).map_err(|_| malformed()),
            Err(_) => parse_text_invocation_policy(input).map_err(|_| malformed()),
        }
    }

    /// Checks if this policy applies to the given command.
    pub fn applies_to_command(commands: &[String], current_command: &str) -> bool {
        if commands.is_empty() {
            return true;
        }
        let hierarchy = get_command_ancestry(current_command);
        commands
            .iter()
            .any(|cmd| hierarchy.contains(&cmd.as_str()) || cmd == current_command)
    }
}

/// Protobuf text format of a `FlagPolicy` (`FlagPolicy.toString()`), as used in Bazel's error messages.
pub fn flag_policy_text(f: &FlagPolicy) -> String {
    fn q(s: &str) -> String {
        let mut o = String::from("\"");
        for c in s.chars() {
            match c {
                '"' => o.push_str("\\\""),
                '\\' => o.push_str("\\\\"),
                '\n' => o.push_str("\\n"),
                _ => o.push(c),
            }
        }
        o.push('"');
        o
    }
    fn repl(o: &mut String, r: &Option<ReplacementValue>) {
        match r {
            Some(ReplacementValue::NewValue(v)) => {
                let _ = writeln!(o, "  new_value: {}", q(v));
            }
            Some(ReplacementValue::UseDefault) => o.push_str("  use_default {\n  }\n"),
            None => {}
        }
    }
    let mut o = format!("flag_name: {}\n", q(&f.flag_name));
    for c in &f.commands {
        let _ = writeln!(o, "commands: {}", q(c));
    }
    match &f.operation {
        Some(PolicyOperation::SetValue(sv)) => {
            o.push_str("set_value {\n");
            for v in &sv.flag_values {
                let _ = writeln!(o, "  flag_value: {}", q(v));
            }
            let b = match sv.behavior {
                SetValueBehavior::Undefined if sv.behavior_set => Some("UNDEFINED"),
                SetValueBehavior::Undefined => None,
                SetValueBehavior::AllowOverrides => Some("ALLOW_OVERRIDES"),
                SetValueBehavior::Append => Some("APPEND"),
                SetValueBehavior::FinalValueIgnoreOverrides => Some("FINAL_VALUE_IGNORE_OVERRIDES"),
                SetValueBehavior::FinalValueThrowOnOverride => {
                    Some("FINAL_VALUE_THROW_ON_OVERRIDE")
                }
            };
            if let Some(b) = b {
                let _ = writeln!(o, "  behavior: {b}");
            }
            o.push_str("}\n");
        }
        Some(PolicyOperation::UseDefault(_)) => o.push_str("use_default {\n}\n"),
        Some(PolicyOperation::DisallowValues(d)) => {
            o.push_str("disallow_values {\n");
            for v in &d.disallowed_values {
                let _ = writeln!(o, "  disallowed_values: {}", q(v));
            }
            repl(&mut o, &d.replacement);
            o.push_str("}\n");
        }
        Some(PolicyOperation::AllowValues(a)) => {
            o.push_str("allow_values {\n");
            for v in &a.allowed_values {
                let _ = writeln!(o, "  allowed_values: {}", q(v));
            }
            repl(&mut o, &a.replacement);
            o.push_str("}\n");
        }
        None => {}
    }
    if let Some(m) = &f.custom_error_message {
        let _ = writeln!(o, "custom_error_message: {}", q(m));
    }
    o
}

// ---------------------------------------------------------------------------
// Base64 decoder
// ---------------------------------------------------------------------------

pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
    use base64::Engine as _;
    // Padding-free, tolerant of non-canonical trailing bits.
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_encode_padding(false)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone)
            .with_decode_allow_trailing_bits(true),
    );
    let clean: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    // Everything from the first `=` on is ignored.
    let body = clean.split('=').next().unwrap_or("");
    if let Some(c) = body
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '+' || *c == '/'))
    {
        return Err(format!("Invalid base64 character: '{c}'"));
    }
    // A single trailing sextet carries fewer than 8 bits and yields no byte.
    let body = if body.len() % 4 == 1 {
        &body[..body.len() - 1]
    } else {
        body
    };
    LENIENT
        .decode(body)
        .map_err(|_| "Invalid base64 input".to_string())
}

/// Guava `BaseEncoding.base64().decode(CharMatcher.whitespace().removeFrom(input))`: padding is
/// required (the length must be a multiple of 4) and may only appear at the end.
pub fn base64_decode_strict(input: &str) -> Result<Vec<u8>, String> {
    let clean: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    let body = clean.trim_end_matches('=');
    let pad = clean.len() - body.len();
    if !clean.len().is_multiple_of(4) || pad > 2 || body.contains('=') {
        return Err("Invalid base64 input".to_string());
    }
    base64_decode(body)
}

// ---------------------------------------------------------------------------
// Binary wire decoder
// ---------------------------------------------------------------------------

pub fn decode_binary_invocation_policy(
    buf: &[u8],
) -> Result<InvocationPolicy, OptionsParsingError> {
    let mut policy = InvocationPolicy::default();
    let mut pos = 0;

    while pos < buf.len() {
        let (field, wire_type) = tag(buf, &mut pos)?;
        match (field, wire_type) {
            (1, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                let sub = bytes(buf, &mut pos)?;
                policy.flag_policies.push(decode_flag_policy(sub)?);
            }
            (2, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                // A repeated occurrence of a singular message field is merged.
                let sub = bytes(buf, &mut pos)?;
                decode_strategy_policy(sub, &mut policy.strategy_policy)?;
            }
            _ => skip_field(wire_type, buf, &mut pos)?,
        }
    }
    Ok(policy)
}

fn perr(e: zel_proto::DecodeError) -> OptionsParsingError {
    OptionsParsingError::new(e.0)
}

fn tag(buf: &[u8], pos: &mut usize) -> Result<(u32, u32), OptionsParsingError> {
    let (field, wt) = wire::decode_tag(buf, pos).map_err(perr)?;
    if field == 0 {
        return Err(OptionsParsingError::new("invalid tag 0"));
    }
    Ok((field, wt))
}

fn bytes<'a>(buf: &'a [u8], pos: &mut usize) -> Result<&'a [u8], OptionsParsingError> {
    wire::decode_bytes(buf, pos).map_err(perr)
}

/// A proto2 `string` field; invalid UTF-8 is replaced, as `ByteString.toStringUtf8` does.
fn string(buf: &[u8], pos: &mut usize) -> Result<String, OptionsParsingError> {
    Ok(String::from_utf8_lossy(bytes(buf, pos)?).into_owned())
}

fn varint(buf: &[u8], pos: &mut usize) -> Result<u64, OptionsParsingError> {
    wire::decode_varint(buf, pos).map_err(perr)
}

fn decode_strategy_policy(buf: &[u8], out: &mut StrategyPolicy) -> Result<(), OptionsParsingError> {
    let mut pos = 0;
    while pos < buf.len() {
        let (field, wt) = tag(buf, &mut pos)?;
        match (field, wt) {
            (1, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                decode_mnemonic_policy(bytes(buf, &mut pos)?, &mut out.mnemonic_policy)?
            }
            (2, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                decode_mnemonic_policy(bytes(buf, &mut pos)?, &mut out.dynamic_remote_policy)?
            }
            (3, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                decode_mnemonic_policy(bytes(buf, &mut pos)?, &mut out.dynamic_local_policy)?
            }
            _ => skip_field(wt, buf, &mut pos)?,
        }
    }
    Ok(())
}

fn decode_mnemonic_policy(buf: &[u8], out: &mut MnemonicPolicy) -> Result<(), OptionsParsingError> {
    let mut pos = 0;
    while pos < buf.len() {
        let (field, wt) = tag(buf, &mut pos)?;
        match (field, wt) {
            (1, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                out.default_allowlist.push(string(buf, &mut pos)?)
            }
            (2, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                let sub = bytes(buf, &mut pos)?;
                let mut e = StrategiesForMnemonic::default();
                let mut p = 0;
                while p < sub.len() {
                    let (f, w) = tag(sub, &mut p)?;
                    match (f, w) {
                        (1, wire::WIRE_TYPE_LENGTH_DELIMITED) => e.mnemonic = string(sub, &mut p)?,
                        (2, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                            e.strategies.push(string(sub, &mut p)?)
                        }
                        _ => skip_field(w, sub, &mut p)?,
                    }
                }
                out.strategy_allowlist.push(e);
            }
            _ => skip_field(wt, buf, &mut pos)?,
        }
    }
    Ok(())
}

fn decode_flag_policy(buf: &[u8]) -> Result<FlagPolicy, OptionsParsingError> {
    let mut flag_name = String::new();
    let mut commands = Vec::new();
    let mut operation = None;
    let mut custom_error_message = None;
    let mut pos = 0;

    while pos < buf.len() {
        let (field, wire_type) = tag(buf, &mut pos)?;
        match (field, wire_type) {
            (1, wire::WIRE_TYPE_LENGTH_DELIMITED) => flag_name = string(buf, &mut pos)?,
            (2, wire::WIRE_TYPE_LENGTH_DELIMITED) => commands.push(string(buf, &mut pos)?),
            (3, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                let sub = bytes(buf, &mut pos)?;
                operation = Some(PolicyOperation::SetValue(decode_set_value(sub)?));
            }
            (4, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                let sub = bytes(buf, &mut pos)?;
                // `UseDefault` has no fields; its contents are still validated as wire data.
                let mut p = 0;
                while p < sub.len() {
                    let (_, w) = tag(sub, &mut p)?;
                    skip_field(w, sub, &mut p)?;
                }
                operation = Some(PolicyOperation::UseDefault(UseDefault));
            }
            (5, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                let sub = bytes(buf, &mut pos)?;
                operation = Some(PolicyOperation::DisallowValues(decode_disallow_values(
                    sub,
                )?));
            }
            (6, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                let sub = bytes(buf, &mut pos)?;
                operation = Some(PolicyOperation::AllowValues(decode_allow_values(sub)?));
            }
            (7, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                custom_error_message = Some(string(buf, &mut pos)?)
            }
            _ => skip_field(wire_type, buf, &mut pos)?,
        }
    }

    Ok(FlagPolicy {
        flag_name,
        commands,
        operation,
        custom_error_message,
    })
}

fn behavior_from(v: u64) -> SetValueBehavior {
    match v {
        1 => SetValueBehavior::AllowOverrides,
        2 => SetValueBehavior::Append,
        3 => SetValueBehavior::FinalValueIgnoreOverrides,
        4 => SetValueBehavior::FinalValueThrowOnOverride,
        _ => SetValueBehavior::Undefined,
    }
}

fn decode_set_value(buf: &[u8]) -> Result<SetValue, OptionsParsingError> {
    let mut flag_values = Vec::new();
    let mut behavior = SetValueBehavior::Undefined;
    let mut behavior_set = false;
    let mut pos = 0;

    while pos < buf.len() {
        let (field, wire_type) = tag(buf, &mut pos)?;
        match (field, wire_type) {
            (1, wire::WIRE_TYPE_LENGTH_DELIMITED) => flag_values.push(string(buf, &mut pos)?),
            (4, wire::WIRE_TYPE_VARINT) => {
                let v = varint(buf, &mut pos)?;
                // Unknown enum numbers are kept as unknown fields by protobuf, not as a value.
                if v <= 4 {
                    behavior_set = true;
                    behavior = behavior_from(v);
                }
            }
            _ => skip_field(wire_type, buf, &mut pos)?,
        }
    }
    Ok(SetValue {
        flag_values,
        behavior,
        behavior_set,
    })
}

fn decode_replacement_msg(
    buf: &[u8],
    values_field: u32,
) -> Result<(Vec<String>, Option<ReplacementValue>), OptionsParsingError> {
    let mut values = Vec::new();
    let mut replacement = None;
    let mut pos = 0;
    while pos < buf.len() {
        let (field, wire_type) = tag(buf, &mut pos)?;
        match (field, wire_type) {
            (f, wire::WIRE_TYPE_LENGTH_DELIMITED) if f == values_field => {
                values.push(string(buf, &mut pos)?)
            }
            (3, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                replacement = Some(ReplacementValue::NewValue(string(buf, &mut pos)?));
            }
            (4, wire::WIRE_TYPE_LENGTH_DELIMITED) => {
                let sub = bytes(buf, &mut pos)?;
                let mut p = 0;
                while p < sub.len() {
                    let (_, w) = tag(sub, &mut p)?;
                    skip_field(w, sub, &mut p)?;
                }
                replacement = Some(ReplacementValue::UseDefault);
            }
            _ => skip_field(wire_type, buf, &mut pos)?,
        }
    }
    Ok((values, replacement))
}

fn decode_disallow_values(buf: &[u8]) -> Result<DisallowValues, OptionsParsingError> {
    let (disallowed_values, replacement) = decode_replacement_msg(buf, 1)?;
    Ok(DisallowValues {
        disallowed_values,
        replacement,
    })
}

fn decode_allow_values(buf: &[u8]) -> Result<AllowValues, OptionsParsingError> {
    let (allowed_values, replacement) = decode_replacement_msg(buf, 1)?;
    Ok(AllowValues {
        allowed_values,
        replacement,
    })
}

fn skip_field(wire_type: u32, buf: &[u8], pos: &mut usize) -> Result<(), OptionsParsingError> {
    match wire_type {
        wire::WIRE_TYPE_VARINT => {
            varint(buf, pos)?;
        }
        wire::WIRE_TYPE_LENGTH_DELIMITED => {
            bytes(buf, pos)?;
        }
        wire::WIRE_TYPE_32BIT | wire::WIRE_TYPE_64BIT => {
            let n = if wire_type == wire::WIRE_TYPE_32BIT {
                4
            } else {
                8
            };
            if buf.len() - *pos < n {
                return Err(OptionsParsingError::new("truncated message"));
            }
            *pos += n;
        }
        _ => {
            return Err(OptionsParsingError::new(format!(
                "Invalid wire type {wire_type}"
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Text format proto parser (`TextFormat.merge` semantics for `blaze.invocation_policy`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Str(Vec<u8>),
    Num(String),
    Colon,
    Open(char),
    Close(char),
    LBracket,
    RBracket,
    Comma,
    Semi,
}

fn malformed() -> OptionsParsingError {
    OptionsParsingError::new("text format parse error")
}

fn tokenize_proto_text(input: &str) -> Result<Vec<Tok>, OptionsParsingError> {
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    let mut toks = Vec::new();
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == ':' {
            toks.push(Tok::Colon);
            i += 1;
        } else if c == '{' || c == '<' {
            toks.push(Tok::Open(c));
            i += 1;
        } else if c == '}' || c == '>' {
            toks.push(Tok::Close(c));
            i += 1;
        } else if c == '[' {
            toks.push(Tok::LBracket);
            i += 1;
        } else if c == ']' {
            toks.push(Tok::RBracket);
            i += 1;
        } else if c == ',' {
            toks.push(Tok::Comma);
            i += 1;
        } else if c == ';' {
            toks.push(Tok::Semi);
            i += 1;
        } else if c == '"' || c == '\'' {
            let quote = c;
            i += 1;
            let mut bytes: Vec<u8> = Vec::new();
            let mut closed = false;
            while i < chars.len() {
                let ch = chars[i];
                i += 1;
                if ch == quote {
                    closed = true;
                    break;
                }
                if ch == '\n' {
                    return Err(malformed());
                }
                if ch != '\\' {
                    let mut buf = [0u8; 4];
                    bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    continue;
                }
                let Some(&e) = chars.get(i) else {
                    return Err(malformed());
                };
                i += 1;
                match e {
                    'a' => bytes.push(7),
                    'b' => bytes.push(8),
                    'f' => bytes.push(12),
                    'n' => bytes.push(b'\n'),
                    'r' => bytes.push(b'\r'),
                    't' => bytes.push(b'\t'),
                    'v' => bytes.push(11),
                    '\\' | '\'' | '"' | '?' => bytes.push(e as u8),
                    '0'..='7' => {
                        let mut v = e.to_digit(8).unwrap();
                        for _ in 0..2 {
                            match chars.get(i).and_then(|d| d.to_digit(8)) {
                                Some(d) => {
                                    v = v * 8 + d;
                                    i += 1;
                                }
                                None => break,
                            }
                        }
                        if v > 0xFF {
                            return Err(malformed());
                        }
                        bytes.push(v as u8);
                    }
                    'u' | 'U' => {
                        let n = if e == 'u' { 4 } else { 8 };
                        let mut v = 0u32;
                        for _ in 0..n {
                            let d = chars
                                .get(i)
                                .and_then(|d| d.to_digit(16))
                                .ok_or_else(malformed)?;
                            v = v.checked_mul(16).ok_or_else(malformed)? + d;
                            i += 1;
                        }
                        let c = char::from_u32(v).ok_or_else(malformed)?;
                        let mut buf = [0u8; 4];
                        bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                    }
                    'x' | 'X' => {
                        let Some(mut v) = chars.get(i).and_then(|d| d.to_digit(16)) else {
                            return Err(malformed());
                        };
                        i += 1;
                        if let Some(d) = chars.get(i).and_then(|d| d.to_digit(16)) {
                            v = v * 16 + d;
                            i += 1;
                        }
                        bytes.push(v as u8);
                    }
                    _ => return Err(malformed()),
                }
            }
            if !closed {
                return Err(malformed());
            }
            toks.push(Tok::Str(bytes));
        } else if c.is_ascii_alphabetic() || c == '_' {
            let st = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            toks.push(Tok::Ident(chars[st..i].iter().collect()));
        } else if c.is_ascii_digit() || c == '-' || c == '.' {
            let st = i;
            i += 1;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '.' | '+' | '-' | '_'))
            {
                i += 1;
            }
            toks.push(Tok::Num(chars[st..i].iter().collect()));
        } else {
            return Err(malformed());
        }
    }
    Ok(toks)
}

#[derive(Debug, Clone)]
enum Node {
    Str(String),
    Ident(String),
    Num(String),
    Msg(Vec<(String, Node)>),
}

fn parse_fields(
    t: &[Tok],
    i: &mut usize,
    closing: Option<char>,
) -> Result<Vec<(String, Node)>, OptionsParsingError> {
    let mut out = Vec::new();
    loop {
        match (t.get(*i), closing) {
            (None, None) => return Ok(out),
            (None, Some(_)) => return Err(malformed()),
            (Some(Tok::Close(c)), Some(want)) if *c == want => {
                *i += 1;
                return Ok(out);
            }
            _ => {}
        }
        let Some(Tok::Ident(name)) = t.get(*i) else {
            return Err(malformed());
        };
        let name = name.clone();
        *i += 1;
        let has_colon = matches!(t.get(*i), Some(Tok::Colon));
        if has_colon {
            *i += 1;
        }
        let parse_value = |i: &mut usize| -> Result<Node, OptionsParsingError> {
            match t.get(*i) {
                Some(Tok::Open(c)) => {
                    let close = if *c == '{' { '}' } else { '>' };
                    *i += 1;
                    Ok(Node::Msg(parse_fields(t, i, Some(close))?))
                }
                Some(Tok::Str(_)) if has_colon => {
                    // Adjacent string literals concatenate as bytes; invalid UTF-8 is replaced
                    // (`ByteString.toStringUtf8`).
                    let mut s: Vec<u8> = Vec::new();
                    while let Some(Tok::Str(x)) = t.get(*i) {
                        s.extend_from_slice(x);
                        *i += 1;
                    }
                    Ok(Node::Str(String::from_utf8_lossy(&s).into_owned()))
                }
                Some(Tok::Ident(x)) if has_colon => {
                    *i += 1;
                    Ok(Node::Ident(x.clone()))
                }
                Some(Tok::Num(x)) if has_colon => {
                    *i += 1;
                    Ok(Node::Num(x.clone()))
                }
                _ => Err(malformed()),
            }
        };
        if has_colon && matches!(t.get(*i), Some(Tok::LBracket)) {
            *i += 1;
            if matches!(t.get(*i), Some(Tok::RBracket)) {
                *i += 1;
            } else {
                loop {
                    out.push((name.clone(), parse_value(i)?));
                    match t.get(*i) {
                        Some(Tok::Comma) => *i += 1,
                        Some(Tok::RBracket) => {
                            *i += 1;
                            break;
                        }
                        _ => return Err(malformed()),
                    }
                }
            }
        } else {
            out.push((name, parse_value(i)?));
        }
        if matches!(t.get(*i), Some(Tok::Comma | Tok::Semi)) {
            *i += 1;
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Str,
    /// A message field; the payload names its schema (see `schema_by_name`).
    Msg(&'static str),
    Enum(&'static [(&'static str, i32)]),
}

struct Field {
    name: &'static str,
    kind: Kind,
    repeated: bool,
    oneof: Option<&'static str>,
}

const fn f(name: &'static str, kind: Kind, repeated: bool, oneof: Option<&'static str>) -> Field {
    Field {
        name,
        kind,
        repeated,
        oneof,
    }
}

const BEHAVIOR_ENUM: &[(&str, i32)] = &[
    ("UNDEFINED", 0),
    ("ALLOW_OVERRIDES", 1),
    ("APPEND", 2),
    ("FINAL_VALUE_IGNORE_OVERRIDES", 3),
    ("FINAL_VALUE_THROW_ON_OVERRIDE", 4),
];

static INVOCATION_POLICY: &[Field] = &[
    f("flag_policies", Kind::Msg("FlagPolicy"), true, None),
    f("strategy_policy", Kind::Msg("StrategyPolicy"), false, None),
];
static FLAG_POLICY: &[Field] = &[
    f("flag_name", Kind::Str, false, None),
    f("commands", Kind::Str, true, None),
    f("set_value", Kind::Msg("SetValue"), false, Some("operation")),
    f(
        "use_default",
        Kind::Msg("UseDefault"),
        false,
        Some("operation"),
    ),
    f(
        "disallow_values",
        Kind::Msg("DisallowValues"),
        false,
        Some("operation"),
    ),
    f(
        "allow_values",
        Kind::Msg("AllowValues"),
        false,
        Some("operation"),
    ),
    f("custom_error_message", Kind::Str, false, None),
];
static SET_VALUE: &[Field] = &[
    f("flag_value", Kind::Str, true, None),
    f("behavior", Kind::Enum(BEHAVIOR_ENUM), false, None),
];
static USE_DEFAULT: &[Field] = &[];
static DISALLOW_VALUES: &[Field] = &[
    f("disallowed_values", Kind::Str, true, None),
    f("new_value", Kind::Str, false, Some("replacement_value")),
    f(
        "use_default",
        Kind::Msg("UseDefault"),
        false,
        Some("replacement_value"),
    ),
];
static ALLOW_VALUES: &[Field] = &[
    f("allowed_values", Kind::Str, true, None),
    f("new_value", Kind::Str, false, Some("replacement_value")),
    f(
        "use_default",
        Kind::Msg("UseDefault"),
        false,
        Some("replacement_value"),
    ),
];
static STRATEGY_POLICY: &[Field] = &[
    f("mnemonic_policy", Kind::Msg("MnemonicPolicy"), false, None),
    f(
        "dynamic_remote_policy",
        Kind::Msg("MnemonicPolicy"),
        false,
        None,
    ),
    f(
        "dynamic_local_policy",
        Kind::Msg("MnemonicPolicy"),
        false,
        None,
    ),
];
static MNEMONIC_POLICY: &[Field] = &[
    f("default_allowlist", Kind::Str, true, None),
    f(
        "strategy_allowlist",
        Kind::Msg("StrategiesForMnemonic"),
        true,
        None,
    ),
];
static STRATEGIES_FOR_MNEMONIC: &[Field] = &[
    f("mnemonic", Kind::Str, false, None),
    f("strategy", Kind::Str, true, None),
];

fn schema_by_name(name: &str) -> &'static [Field] {
    match name {
        "FlagPolicy" => FLAG_POLICY,
        "SetValue" => SET_VALUE,
        "UseDefault" => USE_DEFAULT,
        "DisallowValues" => DISALLOW_VALUES,
        "AllowValues" => ALLOW_VALUES,
        "StrategyPolicy" => STRATEGY_POLICY,
        "MnemonicPolicy" => MNEMONIC_POLICY,
        _ => STRATEGIES_FOR_MNEMONIC,
    }
}

/// Type-checks `fields` against `schema` and merges them as `TextFormat.merge` does with the default
/// `ALLOW_SINGULAR_OVERWRITES` policy: an unknown field or a wrong value kind is an error; a repeated
/// singular scalar keeps the last value; a repeated singular message is merged; setting one member
/// of a oneof clears the others.
fn normalize(
    fields: &[(String, Node)],
    schema: &[Field],
) -> Result<Vec<(String, Node)>, OptionsParsingError> {
    let mut acc: Vec<(String, Node)> = Vec::new();
    for (name, node) in fields {
        let Some(fd) = schema.iter().find(|fd| fd.name == name) else {
            return Err(malformed());
        };
        match (fd.kind, node) {
            (Kind::Str, Node::Str(_)) => {}
            (Kind::Enum(vals), Node::Ident(x)) => {
                if !vals.iter().any(|(n, _)| n == x) {
                    return Err(malformed());
                }
            }
            (Kind::Enum(vals), Node::Num(x)) => match parse_int(x) {
                Ok(v) if vals.iter().any(|(_, n)| *n == v) => {}
                _ => return Err(malformed()),
            },
            (Kind::Msg(_), Node::Msg(_)) => {}
            _ => return Err(malformed()),
        }
        if let Some(o) = fd.oneof {
            let others: Vec<&str> = schema
                .iter()
                .filter(|g| g.oneof == Some(o) && g.name != fd.name)
                .map(|g| g.name)
                .collect();
            acc.retain(|(n, _)| !others.contains(&n.as_str()));
        }
        if !fd.repeated {
            if let (Kind::Msg(_), Node::Msg(new_children)) = (fd.kind, node) {
                if let Some((_, Node::Msg(existing))) = acc.iter_mut().find(|(n, _)| n == name) {
                    existing.extend(new_children.iter().cloned());
                    continue;
                }
            }
            acc.retain(|(n, _)| n != name);
        }
        acc.push((name.clone(), node.clone()));
    }
    // Recurse into message fields (after merging, so merged children are normalized together).
    let mut out = Vec::with_capacity(acc.len());
    for (name, node) in acc {
        let fd = schema.iter().find(|fd| fd.name == name).unwrap();
        match (fd.kind, node) {
            (Kind::Msg(sub), Node::Msg(children)) => {
                out.push((name, Node::Msg(normalize(&children, schema_by_name(sub))?)));
            }
            (_, node) => out.push((name, node)),
        }
    }
    Ok(out)
}

/// Decimal, `0x` hexadecimal or `0`-prefixed octal integer literal (protobuf text format).
fn parse_int(x: &str) -> Result<i32, ()> {
    let (neg, body) = match x.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, x),
    };
    let v = if let Some(h) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        i64::from_str_radix(h, 16)
    } else if body.len() > 1 && body.starts_with('0') {
        i64::from_str_radix(&body[1..], 8)
    } else {
        body.parse::<i64>()
    }
    .map_err(|_| ())?;
    i32::try_from(if neg { -v } else { v }).map_err(|_| ())
}

fn strs(fields: &[(String, Node)], name: &str) -> Vec<String> {
    fields
        .iter()
        .filter(|(n, _)| n == name)
        .filter_map(|(_, v)| {
            if let Node::Str(s) = v {
                Some(s.clone())
            } else {
                None
            }
        })
        .collect()
}

fn one_str(fields: &[(String, Node)], name: &str) -> Option<String> {
    strs(fields, name).pop()
}

fn msg<'a>(fields: &'a [(String, Node)], name: &str) -> Option<&'a Vec<(String, Node)>> {
    fields.iter().find(|(n, _)| n == name).and_then(|(_, v)| {
        if let Node::Msg(m) = v {
            Some(m)
        } else {
            None
        }
    })
}

fn enum_number(fields: &[(String, Node)], name: &str, vals: &[(&str, i32)]) -> i32 {
    match fields.iter().find(|(n, _)| n == name).map(|(_, v)| v) {
        Some(Node::Ident(x)) => vals
            .iter()
            .find(|(n, _)| n == x)
            .map(|(_, v)| *v)
            .unwrap_or(0),
        Some(Node::Num(x)) => parse_int(x).unwrap_or(0),
        _ => 0,
    }
}

fn replacement(fields: &[(String, Node)]) -> Option<ReplacementValue> {
    if let Some(v) = one_str(fields, "new_value") {
        Some(ReplacementValue::NewValue(v))
    } else if msg(fields, "use_default").is_some() {
        Some(ReplacementValue::UseDefault)
    } else {
        None
    }
}

fn text_mnemonic_policy(m: &[(String, Node)]) -> MnemonicPolicy {
    let mut out = MnemonicPolicy {
        default_allowlist: strs(m, "default_allowlist"),
        strategy_allowlist: Vec::new(),
    };
    for (n, v) in m {
        if let (true, Node::Msg(e)) = (n == "strategy_allowlist", v) {
            out.strategy_allowlist.push(StrategiesForMnemonic {
                mnemonic: one_str(e, "mnemonic").unwrap_or_default(),
                strategies: strs(e, "strategy"),
            });
        }
    }
    out
}

fn text_strategy_policy(m: &[(String, Node)]) -> StrategyPolicy {
    let get = |name: &str| {
        msg(m, name)
            .map(|x| text_mnemonic_policy(x))
            .unwrap_or_default()
    };
    StrategyPolicy {
        mnemonic_policy: get("mnemonic_policy"),
        dynamic_remote_policy: get("dynamic_remote_policy"),
        dynamic_local_policy: get("dynamic_local_policy"),
    }
}

pub fn parse_text_invocation_policy(input: &str) -> Result<InvocationPolicy, OptionsParsingError> {
    let tokens = tokenize_proto_text(input)?;
    let mut i = 0;
    let fields = parse_fields(&tokens, &mut i, None)?;
    let fields = normalize(&fields, INVOCATION_POLICY)?;
    let mut policy = InvocationPolicy::default();
    for (name, node) in &fields {
        let Node::Msg(m) = node else { continue };
        match name.as_str() {
            "flag_policies" => {
                let operation = if let Some(sv) = msg(m, "set_value") {
                    Some(PolicyOperation::SetValue(SetValue {
                        flag_values: strs(sv, "flag_value"),
                        behavior_set: sv.iter().any(|(n, _)| n == "behavior"),
                        behavior: match enum_number(sv, "behavior", BEHAVIOR_ENUM) {
                            1 => SetValueBehavior::AllowOverrides,
                            2 => SetValueBehavior::Append,
                            3 => SetValueBehavior::FinalValueIgnoreOverrides,
                            4 => SetValueBehavior::FinalValueThrowOnOverride,
                            _ => SetValueBehavior::Undefined,
                        },
                    }))
                } else if msg(m, "use_default").is_some() {
                    Some(PolicyOperation::UseDefault(UseDefault))
                } else if let Some(d) = msg(m, "disallow_values") {
                    Some(PolicyOperation::DisallowValues(DisallowValues {
                        disallowed_values: strs(d, "disallowed_values"),
                        replacement: replacement(d),
                    }))
                } else {
                    msg(m, "allow_values").map(|a| {
                        PolicyOperation::AllowValues(AllowValues {
                            allowed_values: strs(a, "allowed_values"),
                            replacement: replacement(a),
                        })
                    })
                };
                policy.flag_policies.push(FlagPolicy {
                    flag_name: one_str(m, "flag_name").unwrap_or_default(),
                    commands: strs(m, "commands"),
                    operation,
                    custom_error_message: one_str(m, "custom_error_message"),
                });
            }
            "strategy_policy" => policy.strategy_policy = text_strategy_policy(m),
            _ => {}
        }
    }
    Ok(policy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_text_invocation_policy() {
        let text = r#"
flag_policies {
  flag_name: "test_output"
  commands: "test"
  set_value {
    flag_value: "all"
    behavior: FINAL_VALUE_IGNORE_OVERRIDES
  }
}
strategy_policy {
  mnemonic_policy { default_allowlist: "local" }
}
"#;
        let policy = InvocationPolicy::parse(text).unwrap();
        assert_eq!(policy.flag_policies.len(), 1);
        assert_eq!(policy.flag_policies[0].flag_name, "test_output");
        assert_eq!(policy.flag_policies[0].commands, vec!["test"]);
        if let Some(PolicyOperation::SetValue(ref sv)) = policy.flag_policies[0].operation {
            assert_eq!(sv.flag_values, vec!["all"]);
            assert_eq!(sv.behavior, SetValueBehavior::FinalValueIgnoreOverrides);
        } else {
            panic!("Expected SetValue");
        }

        assert_eq!(
            policy.strategy_policy.mnemonic_policy.default_allowlist,
            vec!["local"]
        );
    }
}

#[cfg(test)]
mod strict_text_tests {
    use super::*;

    fn bad(t: &str) {
        assert!(
            InvocationPolicy::parse(t).is_err(),
            "should be malformed: {t}"
        );
    }

    #[test]
    fn rejects_truncated_and_unknown() {
        bad("flag_policies{");
        bad("flag_policies{flag_name:\"jobs\"");
        bad(
            r#"flag_policies{flag_name:"jobs" allow_values{allowed_values:"4" default_value:"4"}}"#,
        );
        bad(r#"flag_policies{flag_name:"jobs" bogus:"x"}"#);
        bad(r#"flag_policies{flag_name:jobs}"#);
        bad(r#"flag_policies{flag_name:"jobs" set_value{behavior:NOPE}}"#);
        bad(r#"flag_policies{flag_name:"jobs" commands:"b"#);
        bad("xyz");
        bad("flag_policies: 3");
    }

    #[test]
    fn accepts_valid_variants() {
        let p = InvocationPolicy::parse(
            r#"flag_policies { flag_name: "jobs" commands: ["build", "test"]; set_value < flag_value: 'a' "b" behavior: 2 > }
               strategy_policy { mnemonic_policy { default_allowlist: "local" } }"#,
        )
        .unwrap();
        assert_eq!(p.flag_policies[0].commands, vec!["build", "test"]);
        match &p.flag_policies[0].operation {
            Some(PolicyOperation::SetValue(sv)) => {
                assert_eq!(sv.flag_values, vec!["ab"]);
                assert_eq!(sv.behavior, SetValueBehavior::Append);
            }
            o => panic!("{o:?}"),
        }
    }
}

thread_local! {
    static DISPATCH_POLICY: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Restores the calling thread's dispatch-level invocation policy on drop.
pub struct DispatchPolicyGuard {
    prev: String,
}

impl Drop for DispatchPolicyGuard {
    fn drop(&mut self) {
        let prev = std::mem::take(&mut self.prev);
        DISPATCH_POLICY.with(|slot| *slot.borrow_mut() = prev);
    }
}

/// Makes `policy` (`RunRequest.invocation_policy`) the dispatch-level policy of the calling thread
/// until the guard is dropped. Bazel parses it once and enforces it on the options of the command
/// (`BlazeCommandDispatcher`: `InvocationPolicyEnforcer`); it is not a command-line option, so
/// commands never see it in their arguments.
pub fn scoped_dispatch_policy(policy: &str) -> DispatchPolicyGuard {
    let prev =
        DISPATCH_POLICY.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), policy.to_string()));
    DispatchPolicyGuard { prev }
}

/// The calling thread's dispatch-level invocation policy (`RunRequest.invocation_policy`), or the
/// empty string.
pub fn dispatch_policy() -> String {
    DISPATCH_POLICY.with(|slot| slot.borrow().clone())
}

#[cfg(test)]
mod base64_equivalence_tests {
    use super::*;

    /// The hand-written decoder this module used before it moved to the `base64` crate.
    fn reference_base64_decode(input: &str) -> Result<Vec<u8>, String> {
        let clean: String = input.chars().filter(|c| !c.is_whitespace()).collect();
        if clean.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(clean.len() * 3 / 4);
        let mut buf = 0u32;
        let mut bits = 0;
        for c in clean.chars() {
            if c == '=' {
                break;
            }
            let val = match c {
                'A'..='Z' => (c as u8 - b'A') as u32,
                'a'..='z' => (c as u8 - b'a' + 26) as u32,
                '0'..='9' => (c as u8 - b'0' + 52) as u32,
                '+' => 62,
                '/' => 63,
                _ => return Err(format!("Invalid base64 character: '{c}'")),
            };
            buf = (buf << 6) | val;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buf >> bits) as u8);
                buf &= (1 << bits) - 1;
            }
        }
        Ok(out)
    }

    #[test]
    fn matches_reference_decoder_exhaustively() {
        // Covers every alphabet class, padding, whitespace, URL-safe and non-ASCII characters.
        let alphabet = ['A', 'Z', 'g', '9', '+', '/', '=', '-', '_', ' ', 'é', '\n'];
        let mut cases = vec![String::new()];
        let mut frontier = vec![String::new()];
        for _ in 0..6 {
            let mut next = Vec::new();
            for s in &frontier {
                for c in alphabet {
                    let mut t = s.clone();
                    t.push(c);
                    next.push(t);
                }
            }
            cases.extend(next.iter().cloned());
            frontier = next;
        }
        for s in &cases {
            let got = base64_decode(s);
            let want = reference_base64_decode(s);
            match (&got, &want) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "input {s:?}"),
                (Err(a), Err(b)) => assert_eq!(a, b, "input {s:?}"),
                _ => panic!("input {s:?}: got {got:?}, want {want:?}"),
            }
        }
    }
}
