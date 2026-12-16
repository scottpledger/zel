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
use zel_starlark::debug::DebugServer;
use zel_starlark::{EvalContext, Lexer, Parser, Value};

const USAGE: &str = "usage: zel-starlark [--debug_port=PORT] [-c command | file]";

fn main() -> ExitCode {
    let mut command: Option<String> = None;
    let mut file: Option<String> = None;
    let mut debug_port: Option<u16> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "-c" {
            match args.next() {
                Some(source) if command.is_none() => command = Some(source),
                _ => return usage(),
            }
        } else if let Some(port) = arg.strip_prefix("--debug_port=") {
            match port.parse() {
                Ok(port) => debug_port = Some(port),
                Err(_) => return usage(),
            }
        } else if arg.starts_with('-') || file.is_some() {
            return usage();
        } else {
            file = Some(arg);
        }
    }
    if command.is_some() && file.is_some() {
        return usage();
    }
    let mut ctx = EvalContext {
        strict_names: true,
        ..EvalContext::default()
    };
    if let Some(port) = debug_port {
        let server = match DebugServer::bind(port) {
            Ok(server) => server,
            Err(err) => {
                eprintln!("cannot bind debug port {port}: {err}");
                return ExitCode::FAILURE;
            }
        };
        eprintln!("Starlark debug server listening on port {}", server.port());
        if let Err(err) = server.wait_for_client() {
            eprintln!("debugger: {err}");
            return ExitCode::FAILURE;
        }
        ctx.debugger = Some(server.new_thread_debugger("main"));
    }
    let result = match (command, file) {
        (Some(source), _) => {
            ctx.file_name = "<command>".into();
            ctx.eval_str(&source).map_err(|e| e.to_string())
        }
        (None, Some(path)) => match std::fs::read_to_string(&path) {
            Ok(source) => {
                ctx.file_name = path;
                ctx.eval_str(&source).map_err(|e| e.to_string())
            }
            Err(err) => Err(format!("cannot read {path}: {err}")),
        },
        (None, None) => repl(&mut ctx).map_err(|e| e.to_string()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::FAILURE
}

/// What the REPL needs to know about the input accumulated so far.
#[derive(Default, PartialEq, Debug)]
struct Pending {
    /// Inside an unterminated string, an open bracket, or after a trailing `\`.
    open: bool,
    /// The input is (part of) a compound statement, which a blank line terminates.
    suite: bool,
}

fn scan_pending(source: &str) -> Pending {
    let chars: Vec<char> = source.chars().collect();
    let mut depth = 0i32;
    let mut i = 0;
    let mut quote: Option<(char, bool)> = None; // (quote char, triple)
    let mut open = false;
    let mut suite = false;
    let mut last_code = ' ';
    while i < chars.len() {
        let c = chars[i];
        if let Some((q, triple)) = quote {
            if c == '\\' {
                i += 2;
                continue;
            }
            if c == q {
                if !triple {
                    quote = None;
                } else if chars.get(i + 1) == Some(&q) && chars.get(i + 2) == Some(&q) {
                    quote = None;
                    i += 2;
                }
            } else if c == '\n' && !triple {
                quote = None; // unterminated single-line string: let the parser report it
            }
            i += 1;
            continue;
        }
        match c {
            '#' => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '"' | '\'' => {
                let triple = chars.get(i + 1) == Some(&c) && chars.get(i + 2) == Some(&c);
                quote = Some((c, triple));
                if triple {
                    i += 2;
                }
                last_code = c;
            }
            '(' | '[' | '{' => {
                depth += 1;
                last_code = c;
            }
            ')' | ']' | '}' => {
                depth = (depth - 1).max(0);
                last_code = c;
            }
            '\\' => {
                if i + 1 >= chars.len() || (chars[i + 1] == '\n' && i + 2 >= chars.len()) {
                    open = true;
                }
                i += 2;
                continue;
            }
            '\n' => {
                if depth == 0 && last_code == ':' {
                    suite = true;
                }
                last_code = ' ';
            }
            c if !c.is_whitespace() => last_code = c,
            _ => {}
        }
        i += 1;
    }
    if depth == 0 && last_code == ':' {
        suite = true;
    }
    Pending {
        open: open || quote.is_some_and(|(_, triple)| triple) || depth > 0,
        suite,
    }
}

fn repl(ctx: &mut EvalContext) -> io::Result<()> {
    ctx.file_name = "<stdin>".into();
    let stdin = io::stdin();
    let interactive = stdin.is_terminal();
    let mut input = stdin.lock();
    let mut source = String::new();
    let mut line = String::new();
    loop {
        if interactive {
            print!("{}", if source.is_empty() { ">>> " } else { "... " });
            io::stdout().flush()?;
        }
        line.clear();
        if input.read_line(&mut line)? == 0 {
            if !source.trim().is_empty() {
                eval_repl(ctx, &source);
            }
            return Ok(());
        }
        let blank = line.trim().is_empty();
        if source.is_empty() && blank {
            continue;
        }
        source.push_str(&line);
        let pending = scan_pending(&source);
        if pending.open || (pending.suite && !blank) {
            continue;
        }
        eval_repl(ctx, &source);
        source.clear();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_pending_detects_incomplete_input() {
        assert_eq!(scan_pending("x = 1\n"), Pending::default());
        assert!(scan_pending("x = [1,\n").open);
        assert!(scan_pending("x = f(1,\n  2\n").open);
        assert!(!scan_pending("x = [1,\n 2]\n").open);
        assert!(scan_pending("x = \"\"\"abc\n").open);
        assert!(!scan_pending("x = \"\"\"abc\"\"\"\n").open);
        assert!(!scan_pending("x = \"[\"\n").open);
        assert!(!scan_pending("x = 1 # (\n").open);
        assert!(scan_pending("x = 1 \\\n").open);
        assert!(scan_pending("if x:\n").suite);
        assert!(scan_pending("x = {\n}\nfor a in b:  # c\n").suite);
        assert!(!scan_pending("d = {'a': 1}\n").suite);
    }
}
