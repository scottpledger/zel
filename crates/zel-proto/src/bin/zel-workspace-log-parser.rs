// Copyright 2026 The Zel Authors. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Parses Bazel's varint-delimited WorkspaceEvent logs as protobuf text.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use zel_proto::dynamic::Msg;

const DELIMITER: &str = "\n---------------------------------------------------------\n";

fn parse<R: Read, W: Write>(
    mut input: R,
    mut output: W,
    excluded: &HashSet<String>,
) -> Result<(), String> {
    while let Some(bytes) = zel_proto::delimited::read(&mut input).map_err(|e| e.to_string())? {
        let event = Msg::decode("workspace_log.WorkspaceEvent", &bytes)
            .map_err(|e| format!("invalid workspace event: {e:?}"))?;
        if !excluded.contains(event.get_str("context")) {
            writeln!(output, "{}", event.to_text()).map_err(|e| e.to_string())?;
            writeln!(output, "{DELIMITER}").map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn run() -> Result<(), String> {
    let mut log_path = None;
    let mut output_path = None;
    let mut excluded = HashSet::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let (name, value) = match arg.split_once('=') {
            Some((name, value)) => (name.to_owned(), value.to_owned()),
            None => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for {arg}"))?;
                (arg, value)
            }
        };
        match name.as_str() {
            "--log_path" => log_path = Some(value),
            "--output_path" => output_path = Some(value),
            "--exclude_rule" => {
                excluded.insert(value);
            }
            _ => return Err(format!("unexpected option: {name}")),
        }
    }
    let log_path = log_path
        .filter(|s| !s.is_empty())
        .ok_or("--log_path needs to be specified")?;
    let input = File::open(&log_path).map_err(|e| format!("{log_path}: {e}"))?;
    match output_path {
        Some(path) if !path.is_empty() => {
            // Staged and committed only after parsing, so an output that aliases the
            // input log cannot truncate it.
            zel_proto::exec_log::write_atomic(&path, |writer| {
                parse(BufReader::new(input), writer, &excluded)
            })
        }
        _ => {
            let stdout = std::io::stdout();
            let mut writer = BufWriter::new(stdout.lock());
            parse(BufReader::new(input), &mut writer, &excluded)?;
            writer.flush().map_err(|e| e.to_string())
        }
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("zel-workspace-log-parser: {e}");
        std::process::exit(1);
    }
}
