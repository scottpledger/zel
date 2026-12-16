// Copyright 2026 The Zel Authors. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use zel_proto::dynamic::Msg;
use zel_proto::exec_log;

fn read(path: &str, runner: Option<&str>) -> Result<Vec<Msg>, String> {
    let file = File::open(path).map_err(|e| format!("{path}: {e}"))?;
    let mut input = BufReader::new(file);
    let prefix = input.fill_buf().map_err(|e| e.to_string())?;
    let maybe_json = prefix.iter().copied().find(|c| !c.is_ascii_whitespace()) == Some(b'{');
    let mut records = if prefix.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        exec_log::read("compact", &mut input)?
    } else if maybe_json {
        // A leading `{` (0x7b) can also be the length byte of a binary log, so
        // fall back to delimited binary parsing when it is not valid JSON.
        match exec_log::read("json", &mut input) {
            Ok(records) => records,
            Err(json_err) => {
                let file = File::open(path).map_err(|e| format!("{path}: {e}"))?;
                exec_log::read("binary", &mut BufReader::new(file)).map_err(|binary_err| {
                    format!("not valid JSON ({json_err}) or binary ({binary_err})")
                })?
            }
        }
    } else {
        exec_log::read("binary", &mut input)?
    };
    if let Some(runner) = runner {
        records.retain(|record| record.get_str("runner") == runner);
    }
    Ok(records)
}

fn output(path: Option<&str>, records: &[Msg]) -> Result<(), String> {
    match path {
        Some(path) => {
            let file = File::create(path).map_err(|e| format!("{path}: {e}"))?;
            let mut writer = BufWriter::new(file);
            exec_log::write_text(&mut writer, records)?;
            writer.flush().map_err(|e| e.to_string())
        }
        None => {
            let stdout = std::io::stdout();
            let mut writer = BufWriter::new(stdout.lock());
            exec_log::write_text(&mut writer, records)?;
            writer.flush().map_err(|e| e.to_string())
        }
    }
}

fn run() -> Result<(), String> {
    let mut logs = Vec::new();
    let mut outputs = Vec::new();
    let mut runner = None;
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
            "--log_path" => logs.push(value),
            "--output_path" => outputs.push(value),
            "--restrict_to_runner" => runner = Some(value),
            _ => return Err(format!("unexpected option: {name}")),
        }
    }
    if logs.is_empty() {
        return Err("--log_path needs to be specified".into());
    }
    if logs.len() > 2 {
        return Err("at most two --log_path values are supported".into());
    }
    if outputs.len() > logs.len() || (logs.len() == 2 && outputs.len() != 2) {
        return Err(
            "two logs require two output paths; too many output paths are not allowed".into(),
        );
    }
    let first = read(&logs[0], runner.as_deref())?;
    output(outputs.first().map(String::as_str), &first)?;
    if logs.len() == 2 {
        let mut second = read(&logs[1], runner.as_deref())?;
        exec_log::order_like(&first, &mut second);
        output(Some(&outputs[1]), &second)?;
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("zel-execlog-parser: {e}");
        std::process::exit(1);
    }
}
