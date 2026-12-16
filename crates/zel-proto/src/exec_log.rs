// Copyright 2026 The Zel Authors. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Utilities for Bazel's delimited `SpawnExec` execution logs.

use crate::dynamic::{Msg, Value};
use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Write};

pub fn read_json<R: Read>(input: &mut R) -> Result<Vec<Msg>, String> {
    let mut data = Vec::new();
    input.read_to_end(&mut data).map_err(|e| e.to_string())?;
    crate::exec_log_json::read(&data)
}

pub fn read_compact<R: Read>(input: &mut R) -> Result<Vec<Msg>, String> {
    crate::exec_log_compact::read(input)
}

/// Streams records to `emit` without retaining the whole log (binary and compact
/// logs are decoded incrementally; JSON logs are parsed, then handed over one by one).
pub fn read_each<R: Read>(
    format: &str,
    input: &mut R,
    emit: &mut dyn FnMut(Msg) -> Result<(), String>,
) -> Result<(), String> {
    match format {
        "binary" => {
            while let Some(bytes) = crate::delimited::read(input).map_err(|e| e.to_string())? {
                emit(
                    Msg::decode("tools.protos.SpawnExec", &bytes)
                        .map_err(|e| format!("invalid SpawnExec: {e}"))?,
                )?;
            }
            Ok(())
        }
        "compact" => crate::exec_log_compact::read_each(input, emit),
        "json" => {
            for record in read_json(input)? {
                emit(record)?;
            }
            Ok(())
        }
        _ => Err(format!("unknown execution log format: {format}")),
    }
}

/// Writes to a sibling temp file and copies it over `path` only on success, so the
/// output is never truncated while the input (which may alias it) is read, and a
/// failed read, parse or conversion leaves any existing output untouched (only an
/// I/O error during the final copy itself, e.g. a full disk, can leave it partial). The final copy writes
/// through the destination (not a rename), preserving symlinks, permissions and
/// ownership, and avoids replacing a file that may still be open on Windows.
pub fn write_atomic(
    path: &str,
    body: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> Result<(), String>,
) -> Result<(), String> {
    let tmp = format!("{path}.tmp-{}", std::process::id());
    let result = (|| {
        let file = std::fs::File::create(&tmp).map_err(|e| format!("{tmp}: {e}"))?;
        let mut writer = std::io::BufWriter::new(file);
        body(&mut writer)?;
        writer.flush().map_err(|e| e.to_string())?;
        drop(writer);
        // Not `fs::copy`, which would overwrite the destination's permissions.
        let mut src = std::fs::File::open(&tmp).map_err(|e| format!("{tmp}: {e}"))?;
        let mut dst = std::fs::File::create(path).map_err(|e| format!("{path}: {e}"))?;
        std::io::copy(&mut src, &mut dst)
            .map(|_| ())
            .map_err(|e| format!("{path}: {e}"))
    })();
    let _ = std::fs::remove_file(&tmp);
    result
}

pub fn read<R: Read>(format: &str, input: &mut R) -> Result<Vec<Msg>, String> {
    match format {
        "binary" => read_binary(input),
        "json" => read_json(input),
        "compact" => read_compact(input),
        _ => Err(format!("unknown execution log format: {format}")),
    }
}

pub fn read_binary<R: Read>(input: &mut R) -> Result<Vec<Msg>, String> {
    let mut records = Vec::new();
    while let Some(bytes) = crate::delimited::read(input).map_err(|e| e.to_string())? {
        records.push(
            Msg::decode("tools.protos.SpawnExec", &bytes)
                .map_err(|e| format!("invalid SpawnExec: {e}"))?,
        );
    }
    Ok(records)
}

pub fn write_binary<W: Write>(output: &mut W, records: &[Msg]) -> Result<(), String> {
    for record in records {
        crate::delimited::write(output, &record.encode_to_vec()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn write_json<W: Write>(output: &mut W, records: &[Msg]) -> Result<(), String> {
    for record in records {
        let json = crate::exec_log_json::write(record);
        output
            .write_all(json.as_bytes())
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn write_text<W: Write>(output: &mut W, records: &[Msg]) -> Result<(), String> {
    for record in records {
        writeln!(
            output,
            "{}\n\n---------------------------------------------------------\n",
            record.to_text()
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn first_output(record: &Msg) -> Option<&str> {
    match record.values("listed_outputs").first() {
        Some(Value::Str(s)) => Some(s),
        _ => None,
    }
}

/// Reorders the second log by the first output's position in the first log.
pub fn order_like(golden: &[Msg], records: &mut [Msg]) {
    let mut positions = HashMap::new();
    let mut next = 0;
    for record in golden {
        if let Some(output) = first_output(record) {
            positions.insert(output.to_owned(), next);
            next += 1;
        }
    }
    records.sort_by_key(|record| {
        first_output(record)
            .and_then(|output| positions.get(output).copied())
            .unwrap_or(usize::MAX)
    });
}

fn sort_key(record: &Msg) -> String {
    if let Some(output) = first_output(record) {
        return format!("1_{output}");
    }
    let mut stripped = Msg::new("tools.protos.SpawnExec");
    for value in record.values("command_args") {
        if let Value::Str(s) = value {
            stripped.set_str("command_args", s);
        }
    }
    for env in record.get_msgs("environment_variables") {
        stripped.set_msg("environment_variables", env.clone());
    }
    stripped.set_msg(
        "platform",
        record
            .get_msg("platform")
            .cloned()
            .unwrap_or_else(|| Msg::new("tools.protos.Platform")),
    );
    for input in record.get_msgs("inputs") {
        stripped.set_msg("inputs", input.clone());
    }
    stripped.set_str("mnemonic", record.get_str("mnemonic"));
    format!("2_{}", stripped.to_text())
}

/// Sorts producers before consumers and otherwise by Bazel's primary-output key.
pub fn stable_sort(records: &mut Vec<Msg>) -> Result<(), String> {
    let mut producers: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, record) in records.iter().enumerate() {
        for output in record.get_msgs("actual_outputs") {
            producers
                .entry(output.get_str("path").to_owned())
                .or_default()
                .push(i);
        }
    }
    let mut blocked_by = vec![BTreeSet::new(); records.len()];
    let mut blocking = vec![BTreeSet::new(); records.len()];
    for (i, record) in records.iter().enumerate() {
        for input in record.get_msgs("inputs") {
            if let Some(indices) = producers.get(input.get_str("path")) {
                for &producer in indices {
                    if blocked_by[i].insert(producer) {
                        blocking[producer].insert(i);
                    }
                }
            }
        }
    }
    let mut ready = BTreeSet::new();
    for (i, record) in records.iter().enumerate() {
        if blocked_by[i].is_empty() {
            ready.insert((sort_key(record), i));
        }
    }
    let mut sorted = Vec::with_capacity(records.len());
    while let Some((key, index)) = ready.pop_first() {
        let _ = key;
        sorted.push(records[index].clone());
        for &dependent in &blocking[index] {
            blocked_by[dependent].remove(&index);
            if blocked_by[dependent].is_empty() {
                ready.insert((sort_key(&records[dependent]), dependent));
            }
        }
    }
    if sorted.len() != records.len() {
        return Err("execution log contains cyclic action dependencies".into());
    }
    *records = sorted;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn(output: &str, input: Option<&str>) -> Msg {
        let mut record = Msg::new("tools.protos.SpawnExec");
        record.set_str("listed_outputs", output);
        let mut file = Msg::new("tools.protos.File");
        file.set_str("path", output);
        record.set_msg("actual_outputs", file);
        if let Some(input) = input {
            let mut file = Msg::new("tools.protos.File");
            file.set_str("path", input);
            record.set_msg("inputs", file);
        }
        record
    }

    #[test]
    fn stable_sort_obeys_dependencies_before_lexical_order() {
        let mut records = vec![
            spawn("a.out", Some("z.out")),
            spawn("z.out", None),
            spawn("b.out", None),
        ];
        stable_sort(&mut records).unwrap();
        let outputs: Vec<_> = records.iter().map(|r| first_output(r).unwrap()).collect();
        assert_eq!(outputs, ["b.out", "z.out", "a.out"]);
        let mut cycle = vec![spawn("a", Some("b")), spawn("b", Some("a"))];
        assert!(stable_sort(&mut cycle).is_err());
    }
}
