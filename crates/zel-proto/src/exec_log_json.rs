// Copyright 2026 The Zel Authors. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::dynamic::Msg;
use crate::json::{self, Json};
use crate::schema::FieldType;
use std::collections::HashSet;

pub(crate) fn read(data: &[u8]) -> Result<Vec<Msg>, String> {
    let mut records = Vec::new();
    read_each(data, &mut |record| {
        records.push(record);
        Ok(())
    })?;
    Ok(records)
}

/// Parses and converts one document at a time, never holding the whole log's trees.
pub(crate) fn read_each(
    data: &[u8],
    emit: &mut dyn FnMut(Msg) -> Result<(), String>,
) -> Result<(), String> {
    std::str::from_utf8(data).map_err(|e| format!("invalid JSON UTF-8: {e}"))?;
    json::parse_each(data, |value| {
        emit(message("tools.protos.SpawnExec", &value)?)
    })
}

fn fraction(value: &str) -> Result<(i64, i64), String> {
    let (seconds, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > 9 || !fraction.bytes().all(|c| c.is_ascii_digit()) {
        return Err("invalid nanosecond fraction".into());
    }
    let seconds = seconds.parse::<i64>().map_err(|e| e.to_string())?;
    let nanos = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<i64>().map_err(|e| e.to_string())? * 10_i64.pow(9 - fraction.len() as u32)
    };
    Ok((seconds, nanos))
}

fn time_message(name: &str, value: &str) -> Result<Msg, String> {
    let mut result = Msg::new(name);
    let (seconds, nanos) = if name == "google.protobuf.Duration" {
        let value = value.strip_suffix('s').ok_or("duration must end with s")?;
        let negative = value.starts_with('-');
        let (seconds, nanos) = fraction(value.strip_prefix('-').unwrap_or(value))?;
        if !(0..=315_576_000_000).contains(&seconds) {
            return Err("duration out of range".into());
        }
        if negative {
            (-seconds, -nanos)
        } else {
            (seconds, nanos)
        }
    } else {
        // RFC 3339 timestamps, including explicit timezone offsets.
        let value = value.as_bytes();
        if value.len() < 20
            || value[4] != b'-'
            || value[7] != b'-'
            || value[10] != b'T'
            || value[13] != b':'
            || value[16] != b':'
        {
            return Err("invalid timestamp".into());
        }
        let number = |start, end| -> Result<i64, String> {
            std::str::from_utf8(&value[start..end])
                .map_err(|e| e.to_string())?
                .parse::<i64>()
                .map_err(|e| e.to_string())
        };
        let year = number(0, 4)?;
        let month = number(5, 7)?;
        let day = number(8, 10)?;
        let hour = number(11, 13)?;
        let minute = number(14, 16)?;
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days_in_month = match month {
            2 => {
                if leap {
                    29
                } else {
                    28
                }
            }
            4 | 6 | 9 | 11 => 30,
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            _ => return Err("invalid timestamp month".into()),
        };
        if !(1..=9999).contains(&year)
            || !(1..=days_in_month).contains(&day)
            || !(0..24).contains(&hour)
            || !(0..60).contains(&minute)
        {
            return Err("timestamp out of range".into());
        }
        let suffix = std::str::from_utf8(&value[17..]).map_err(|e| e.to_string())?;
        let (time, offset) = if let Some(time) = suffix.strip_suffix('Z') {
            (time, 0)
        } else {
            let index = suffix
                .find(['+', '-'])
                .ok_or("timestamp needs a timezone")?;
            let zone = &suffix[index + 1..];
            let (h, m) = zone.split_once(':').ok_or("invalid timestamp timezone")?;
            let h: i64 = h.parse().map_err(|_| "invalid timezone hour")?;
            let m: i64 = m.parse().map_err(|_| "invalid timezone minute")?;
            if !(0..24).contains(&h) || !(0..60).contains(&m) {
                return Err("invalid timestamp timezone".into());
            }
            let offset = (h * 60 + m)
                * 60
                * if suffix.as_bytes()[index] == b'-' {
                    -1
                } else {
                    1
                };
            (&suffix[..index], offset)
        };
        let (second, nanos) = fraction(time)?;
        if !(0..60).contains(&second) {
            return Err("invalid timestamp second".into());
        }
        let y = year - i64::from(month <= 2);
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let mp = month + if month > 2 { -3 } else { 9 };
        let doy = (153 * mp + 2) / 5 + day - 1;
        let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
        (
            days * 86400 + hour * 3600 + minute * 60 + second - offset,
            nanos,
        )
    };
    result.set_int("seconds", seconds).set_int("nanos", nanos);
    Ok(result)
}

fn message(name: &str, value: &Json) -> Result<Msg, String> {
    if matches!(
        name,
        "google.protobuf.Duration" | "google.protobuf.Timestamp"
    ) {
        return time_message(name, value.as_str().ok_or("expected time string")?);
    }
    let mut result = Msg::new(name);
    let object = value.as_object().ok_or("expected protobuf JSON object")?;
    let mut seen = HashSet::new();
    for (key, value) in object {
        let field = result
            .desc()
            .fields
            .iter()
            .find(|field| field.name == *key || field.json_name == *key)
            .ok_or_else(|| format!("unknown field {name}.{key}"))?;
        if !seen.insert(field.number) {
            return Err(format!("duplicate field {name}.{key}"));
        }
        if matches!(value, Json::Null) {
            continue;
        }
        let values = if field.is_repeated() {
            value.as_array().ok_or("expected repeated field array")?
        } else {
            std::slice::from_ref(value)
        };
        for value in values {
            match &field.ty {
                FieldType::Message(name) => {
                    result.set_msg(&field.name, message(name, value)?);
                }
                FieldType::String => {
                    result.set_str(&field.name, value.as_str().ok_or("expected string")?);
                }
                FieldType::Bool => {
                    let Json::Bool(value) = value else {
                        return Err("expected boolean".into());
                    };
                    result.set_bool(&field.name, *value);
                }
                FieldType::Int32 | FieldType::Int64 => {
                    let number = match value {
                        Json::Int(value) => *value,
                        Json::Str(value) => value.parse::<i64>().map_err(|e| e.to_string())?,
                        // Non-integral or out-of-range numbers (the shared parser keeps
                        // every integral `i64` value exact as `Json::Int`).
                        _ => return Err("expected integer".into()),
                    };
                    if field.ty == FieldType::Int32 && i32::try_from(number).is_err() {
                        return Err("int32 out of range".into());
                    }
                    result.set_int(&field.name, number);
                }
                _ => return Err(format!("unsupported execution log JSON field {key}")),
            }
        }
    }
    // Normalize implicit proto3 defaults, including zeros explicitly printed by Bazel.
    Msg::decode(name, &result.encode_to_vec()).map_err(|e| e.to_string())
}

pub(crate) fn write(record: &Msg) -> String {
    fn defaults(message: &Msg) -> Json {
        let mut entries = Vec::new();
        for field in &message.desc().fields {
            if field.is_repeated() {
                let values = message.values(&field.name);
                let json = if values.is_empty() {
                    Json::Arr(Vec::new())
                } else {
                    let serialized = json::parse(message.to_json().as_bytes()).unwrap();
                    let mut value = serialized.get(&field.json_name).unwrap().clone();
                    if let Json::Arr(items) = &mut value {
                        for (item, child) in items.iter_mut().zip(message.get_msgs(&field.name)) {
                            *item = defaults(child);
                        }
                    }
                    value
                };
                entries.push((field.json_name.clone(), json));
            } else if let Some(child) = message.get_msg(&field.name) {
                let value = if matches!(
                    child.type_name(),
                    "google.protobuf.Duration" | "google.protobuf.Timestamp"
                ) {
                    json::parse(child.to_json().as_bytes()).unwrap()
                } else {
                    defaults(child)
                };
                entries.push((field.json_name.clone(), value));
            } else if !message.desc().has_presence(field) {
                let value = match field.ty {
                    FieldType::String => Json::Str(message.get_str(&field.name).to_owned()),
                    FieldType::Bool => Json::Bool(message.get_bool(&field.name)),
                    FieldType::Int64 => Json::Str(message.get_i64(&field.name).to_string()),
                    _ => Json::Int(message.get_i64(&field.name)),
                };
                entries.push((field.json_name.clone(), value));
            }
        }
        Json::Obj(entries)
    }
    fn pretty(value: &Json, depth: usize, out: &mut String) {
        match value {
            Json::Obj(entries) => {
                out.push_str("{\n");
                for (index, (key, value)) in entries.iter().enumerate() {
                    out.push_str(&"  ".repeat(depth + 1));
                    out.push_str(&json::escape(key));
                    out.push_str(": ");
                    pretty(value, depth + 1, out);
                    out.push_str(if index + 1 == entries.len() {
                        "\n"
                    } else {
                        ",\n"
                    });
                }
                out.push_str(&"  ".repeat(depth));
                out.push('}');
            }
            Json::Arr(entries) if !entries.is_empty() => {
                out.push_str("[\n");
                for (index, value) in entries.iter().enumerate() {
                    out.push_str(&"  ".repeat(depth + 1));
                    pretty(value, depth + 1, out);
                    out.push_str(if index + 1 == entries.len() {
                        "\n"
                    } else {
                        ",\n"
                    });
                }
                out.push_str(&"  ".repeat(depth));
                out.push(']');
            }
            _ => out.push_str(&value.to_compact()),
        }
    }
    let mut out = String::new();
    pretty(&defaults(record), 0, &mut out);
    out
}
