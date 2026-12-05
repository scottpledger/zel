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

use std::io::{self, BufRead, IsTerminal, Write};
use std::process::ExitCode;
use zel_starlark::{EvalContext, Lexer, Parser, Value};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut ctx = EvalContext::default();
    ctx.strict_names = true;
    match (args.next(), args.next(), args.next()) {
        (Some(flag), Some(source), None) if flag == "-c" => {
            ctx.file_name = "<command>".into();
            match ctx.eval_str(&source) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("{err}");
                    ExitCode::FAILURE
                }
            }
        }
        (None, None, None) => match repl(&mut ctx) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("{err}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("usage: zel-starlark [-c command]");
            ExitCode::FAILURE
        }
    }
}

fn repl(ctx: &mut EvalContext) -> io::Result<()> {
    ctx.file_name = "<stdin>".into();
    let stdin = io::stdin();
    let interactive = stdin.is_terminal();
    let mut input = stdin.lock();
    let mut source = String::new();
    let mut line = String::new();
    let mut suite = false;
    loop {
        if interactive {
            print!("{}", if source.is_empty() { ">>> " } else { "... " });
            io::stdout().flush()?;
        }
        line.clear();
        if input.read_line(&mut line)? == 0 {
            if !source.is_empty() {
                eval_repl(ctx, &source);
            }
            return Ok(());
        }
        if source.is_empty() {
            let trimmed = line.trim_end();
            suite = trimmed.ends_with(':');
        }
        let blank = line.trim().is_empty();
        source.push_str(&line);
        if !suite || blank {
            eval_repl(ctx, &source);
            source.clear();
            suite = false;
        }
    }
}

fn eval_repl(ctx: &mut EvalContext, source: &str) {
    let expression = Lexer::new(&ctx.file_name, source)
        .lex_all()
        .ok()
        .and_then(|tokens| Parser::new(tokens).parse_complete_expr().ok());
    if let Some(expr) = expression {
        match ctx.eval_expr(&expr) {
            Ok(Value::None) => {}
            Ok(value) => println!("{}", value.repr()),
            Err(err) => eprintln!("{err}"),
        }
    } else if let Err(err) = ctx.eval_str(source) {
        eprintln!("{err}");
    }
}
