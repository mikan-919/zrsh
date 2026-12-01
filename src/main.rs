use std::process::exit;
use std::time::Instant;
use zrsh::{parse, Shell};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut profile = false;
    let mut parse_only = false;
    let mut command: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--profile" => profile = true,
            "--parse-only" => parse_only = true,
            "-c" => {
                command = Some(args.get(i + 1).cloned().unwrap_or_default());
                i += 1;
                rest.extend_from_slice(&args[i + 1..]);
                break;
            }
            "--help" | "-h" => {
                println!("usage: zrsh [--profile] [--parse-only] [-c SCRIPT] [FILE [ARG...]]");
                return;
            }
            arg if arg.starts_with('-') => {
                eprintln!("zrsh: unknown option: {}", arg);
                exit(2);
            }
            arg => {
                command = None;
                rest.push(arg.to_string());
                rest.extend_from_slice(&args[i + 1..]);
                break;
            }
        }
        i += 1;
    }

    let (src, script, script_args) = match command {
        Some(src) => (src, "zrsh".to_string(), rest),
        None => {
            let file = match rest.first() {
                Some(f) => f.clone(),
                None => {
                    eprintln!("usage: zrsh [--profile] [--parse-only] [-c SCRIPT] [FILE [ARG...]]");
                    exit(2);
                }
            };
            match std::fs::read_to_string(&file) {
                Ok(s) => (s, file, rest[1..].to_vec()),
                Err(e) => {
                    eprintln!("zrsh: cannot read {}: {}", file, e);
                    exit(1);
                }
            }
        }
    };

    let mut shell = Shell::default();
    shell.script = script;
    let profiling = profile || std::env::var_os("ZRSH_PROFILE").is_some();
    if !parse_only && !profiling {
        // Line by line, so aliases defined in the script apply to later lines.
        exit(shell.run_script(&src, &script_args));
    }

    let started = Instant::now();
    let program = match parse(&src) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("zrsh: parse error: {}", err.message);
            exit(2); // POSIX shells report syntax errors with status 2
        }
    };
    let parse_ns = started.elapsed().as_nanos();

    if parse_only {
        println!("zrsh: parsed program with {} statements", program.stmts.len());
        for (n, stmt) in program.stmts.iter().enumerate() {
            println!("  [{}] {}", n, stmt.name());
        }
        if profile {
            println!("parse: {} us", parse_ns / 1_000);
        }
        return;
    }

    shell.source = src.clone();
    shell.profile.parse_ns = parse_ns;
    let status = shell.run(&program, &script_args);
    if profiling {
        eprint!("{}", shell.profile.report());
    }
    exit(status);
}
