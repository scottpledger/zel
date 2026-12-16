// Copyright 2026 The Zel Authors. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use zel_proto::exec_log;

fn format_path(value: &str) -> Result<(&str, &str), String> {
    match value.split_once(':') {
        Some((format @ ("binary" | "json" | "compact"), path)) if !path.is_empty() => {
            Ok((format, path))
        }
        _ => Err("expected <type>:<path>, where type is binary, json, or compact".into()),
    }
}

fn run() -> Result<(), String> {
    let mut input = None;
    let mut output = None;
    let mut sort = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--sort" {
            sort = true;
            continue;
        }
        if arg == "--nosort" {
            sort = false;
            continue;
        }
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
            "--input" => input = Some(value),
            "--output" => output = Some(value),
            "--sort" => match value.as_str() {
                "true" | "1" => sort = true,
                "false" | "0" => sort = false,
                _ => return Err(format!("invalid --sort value: {value}")),
            },
            _ => return Err(format!("unexpected option: {name}")),
        }
    }
    let input = input.ok_or("--input must be specified")?;
    let output = output.ok_or("--output must be specified")?;
    let (input_format, input_path) = format_path(&input)?;
    let (output_format, output_path) = format_path(&output)?;
    if output_format == "compact" {
        return Err("compact output is not supported".into());
    }
    let file = File::open(input_path).map_err(|e| format!("{input_path}: {e}"))?;
    let mut input = BufReader::new(file);
    let file = File::create(output_path).map_err(|e| format!("{output_path}: {e}"))?;
    let mut writer = BufWriter::new(file);
    let write =
        |writer: &mut BufWriter<File>, records: &[zel_proto::dynamic::Msg]| match output_format {
            "binary" => exec_log::write_binary(writer, records),
            "json" => exec_log::write_json(writer, records),
            _ => unreachable!(),
        };
    if sort {
        // Sorting needs the whole log; everything else is streamed record by record.
        let mut records = exec_log::read(input_format, &mut input)?;
        exec_log::stable_sort(&mut records)?;
        write(&mut writer, &records)?;
    } else {
        exec_log::read_each(input_format, &mut input, &mut |record| {
            write(&mut writer, std::slice::from_ref(&record))
        })?;
    }
    writer.flush().map_err(|e| e.to_string())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("zel-execlog-converter: {e}");
        std::process::exit(1);
    }
}
