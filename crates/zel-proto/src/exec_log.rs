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
/// logs are decoded incrementally; JSON logs are parsed and converted one document at
/// a time, with only the raw input bytes held).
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
            let mut data = Vec::new();
            input.read_to_end(&mut data).map_err(|e| e.to_string())?;
            crate::exec_log_json::read_each(&data, emit)
        }
        _ => Err(format!("unknown execution log format: {format}")),
    }
}

/// Stages output in an exclusively-created, owner-only temp file next to the
/// (symlink-resolved) destination and commits it only after `body` succeeds, so the
/// output is never truncated while the input (which may alias it) is being read and a
/// failed read, parse or conversion leaves any existing output untouched.
///
/// The commit renames the staged file over the destination, first copying the
/// destination's permissions onto it (a new output gets a normal umask-default mode; ACLs and extended attributes are not carried
/// over; a destination owned by another user is written through instead); since the rename targets the resolved path,
/// symlinks stay in place. If the rename is refused (e.g. the destination is still
/// open on Windows) the bytes are copied through the destination instead. If that
/// also fails, the staged file is kept and named in the error so nothing is lost.
/// Follows output symlinks, including dangling ones, so the link itself is kept and
/// its (possibly not yet existing) target is what gets written.
fn resolve_output_path(path: &str) -> std::path::PathBuf {
    let mut current = std::path::PathBuf::from(path);
    for _ in 0..40 {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => match std::fs::read_link(&current) {
                Ok(link) => {
                    current = match current.parent() {
                        Some(parent) => parent.join(link),
                        None => link,
                    };
                }
                Err(_) => break,
            },
            _ => break,
        }
    }
    std::fs::canonicalize(&current).unwrap_or(current)
}

pub fn write_atomic(
    path: &str,
    body: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> Result<(), String>,
) -> Result<(), String> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let target = resolve_output_path(path);
    if std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("{path}: too many levels of symbolic links"));
    }
    // FIFOs, devices and other special files cannot be replaced by a staged regular
    // file; write straight through them.
    if std::fs::metadata(&target).is_ok_and(|m| !m.is_file()) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&target)
            .map_err(|e| format!("{}: {e}", target.display()))?;
        let mut writer = std::io::BufWriter::new(file);
        body(&mut writer)?;
        return writer
            .flush()
            .map_err(|e| format!("{}: {e}", target.display()));
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mut tmp_name = target.clone().into_os_string();
    tmp_name.push(format!(".tmp-{}-{nanos}", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp_name);

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Owner-only while the (possibly sensitive) log is being written; the final
        // mode is applied just before the commit.
        options.mode(0o600);
    }
    // If creation fails we do not own `tmp`, so return without touching it.
    let file = options
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    if let Err(e) = body(&mut writer).and_then(|()| writer.flush().map_err(|e| e.to_string())) {
        drop(writer);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(writer);

    match std::fs::metadata(&target) {
        Ok(meta) => {
            let _ = std::fs::set_permissions(&tmp, meta.permissions());
        }
        Err(_) => {
            // New output: take the mode a normally created file would get (umask
            // applied) by probing with a scratch file next to it, so the destination
            // itself never appears before the commit.
            let mut probe_name = tmp.clone().into_os_string();
            probe_name.push(".mode");
            let probe = std::path::PathBuf::from(probe_name);
            if let Ok(placeholder) = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe)
            {
                if let Ok(meta) = placeholder.metadata() {
                    let _ = std::fs::set_permissions(&tmp, meta.permissions());
                }
                drop(placeholder);
                let _ = std::fs::remove_file(&probe);
            }
        }
    }
    // A rename gives the output our uid/gid. When the destination's owner or group
    // differs (or its metadata is unreadable) write through it first, which keeps both,
    // and only fall back to a rename if that is refused and the owner is ours.
    #[cfg(unix)]
    let (same_uid, same_gid) = {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(&target), std::fs::metadata(&tmp)) {
            (Ok(old), Ok(new)) => (old.uid() == new.uid(), old.gid() == new.gid()),
            (Err(_), _) => (true, true), // new output: nothing to preserve
            _ => (false, false),
        }
    };
    #[cfg(not(unix))]
    let (same_uid, same_gid) = (true, true);
    if same_uid && same_gid && std::fs::rename(&tmp, &target).is_ok() {
        return Ok(());
    }
    let copied = (|| {
        let mut src = std::fs::File::open(&tmp)?;
        let mut dst = std::fs::File::create(&target)?;
        std::io::copy(&mut src, &mut dst).map(|_| ())
    })();
    match copied {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp);
            Ok(())
        }
        Err(_) if same_uid && std::fs::rename(&tmp, &target).is_ok() => Ok(()),
        Err(e) => Err(format!(
            "{}: {e} (converted output retained at {})",
            target.display(),
            tmp.display()
        )),
    }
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
