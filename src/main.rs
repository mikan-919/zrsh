use std::io::{IsTerminal, Read};
use std::process::exit;
use std::time::Instant;
use zrsh::{parse, Shell};

const USAGE: &str = "usage: zrsh [--version] [--profile] [--parse-only] [-aCefimnuvx] [-o option] [-c SCRIPT [NAME [ARG...]] | -s [ARG...] | FILE [ARG...]]";

fn main() {
    let args: Vec<String> = std::env::args_os().map(zrsh::bytes::from_os_string).collect();
    let mut shell = Shell::default();
    let mut profile = false;
    let mut parse_only = false;
    let mut command = false;
    let mut monitor_given = false; // `-m` / `+m` / `-o monitor` on the command line
    let mut edit_given = false; // `-o vi` / `-o emacs` (or `+o`)
    let mut i = 1;
    // POSIX `sh` options: `-e`, `+e`, `-eu`, `-o name`, `-c`, `-s`; `--` or
    // `-` ends them. `-oo a b` takes one name per `o`, in order.
    while i < args.len() {
        let arg = args[i].as_str();
        i += 1;
        match arg {
            "--profile" => profile = true,
            "--parse-only" => parse_only = true,
            "--version" => {
                println!("zrsh {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                println!("{}", USAGE);
                return;
            }
            "--" | "-" => break,
            _ if arg.len() > 1 && (arg.starts_with('-') || arg.starts_with('+')) && !arg.starts_with("--") => {
                let enable = arg.starts_with('-');
                for c in arg[1..].chars() {
                    monitor_given |= c == 'm';
                    let flag = match c {
                        'c' => Some(&mut command),
                        's' => Some(&mut shell.opts.stdin),
                        'i' => Some(&mut shell.opts.interactive),
                        'l' => None, // login shell: no profile files to read
                        'o' => {
                            let Some(name) = args.get(i) else {
                                eprintln!("zrsh: -o: option requires an argument");
                                exit(2);
                            };
                            i += 1;
                            monitor_given |= name == "monitor";
                            edit_given |= name == "vi" || name == "emacs";
                            // One editing mode at a time (POSIX `set -o vi`).
                            match (name.as_str(), enable) {
                                ("vi", true) => shell.opts.emacs = false,
                                ("emacs", true) => shell.opts.vi = false,
                                _ => {}
                            }
                            let Some(flag) = shell.option_by_name(name) else {
                                eprintln!("zrsh: {}: invalid option name", name);
                                exit(2);
                            };
                            Some(flag)
                        }
                        _ => match shell.option_by_letter(c) {
                            Some(flag) => Some(flag),
                            None => {
                                eprintln!("zrsh: -{}: invalid option", c);
                                exit(2);
                            }
                        },
                    };
                    // `+c` still means "run a command string", as in dash.
                    if let Some(flag) = flag {
                        *flag = enable || c == 'c';
                    }
                }
            }
            _ if arg.starts_with("--") => {
                eprintln!("zrsh: unknown option: {}", arg);
                exit(2);
            }
            _ => {
                i -= 1;
                break;
            }
        }
    }
    let mut operands = args[i..].iter().cloned();
    let profiling = profile || std::env::var_os("ZRSH_PROFILE").is_some();
    // POSIX: interactive with -i, or with no operands and both stdin and
    // stderr on a terminal. Job control is then on by default.
    let stdin_script = !command && (shell.opts.stdin || operands.len() == 0);
    if stdin_script && operands.len() == 0 && std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
        shell.opts.interactive = true;
    }
    if shell.opts.interactive && !monitor_given {
        shell.opts.monitor = true;
    }
    // Interactive shells edit lines in emacs mode unless told otherwise.
    if shell.opts.interactive && !edit_given {
        shell.opts.emacs = true;
    }


    // $0 is the command name after -c's string, else the script, else argv[0].
    let (src, script) = if command {
        let Some(src) = operands.next() else {
            eprintln!("zrsh: -c: option requires an argument");
            exit(2);
        };
        (src, operands.next().unwrap_or_else(|| args[0].clone()))
    } else if stdin_script {
        shell.opts.stdin = true;
        if !parse_only && !profiling {
            shell.script = args[0].clone();
            let script_args: Vec<String> = operands.collect();
            exit(shell.run_stdin(&script_args));
        }
        let mut src = Vec::new();
        if let Err(e) = std::io::stdin().read_to_end(&mut src) {
            eprintln!("zrsh: cannot read stdin: {}", e);
            exit(1);
        }
        (zrsh::bytes::decode_vec(src), args[0].clone())
    } else {
        let file = operands.next().unwrap();
        match std::fs::read(&*zrsh::bytes::os(&file)) {
            Ok(s) => (zrsh::bytes::decode_vec(s), file),
            Err(e) => {
                eprintln!("zrsh: cannot read {}: {}", file, e);
                exit(if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 });
            }
        }
    };
    let script_args: Vec<String> = operands.collect();

    shell.script = script;
    shell.sync_monitor(); // `zrsh -m`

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

    shell.profile.parse_ns = parse_ns;
    let status = shell.run(&program, &script_args);
    if profiling {
        eprint!("{}", shell.profile.report());
    }
    exit(status);
}
