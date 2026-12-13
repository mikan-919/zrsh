#![cfg_attr(not(test), no_main)]

use std::io::{IsTerminal, Read, Write};
use std::time::Instant;
use zrsh::{parse, Options, Shell};

const USAGE: &str = "usage: zrsh [--version] [--profile] [--parse-only] [-aCefimnuvx] [-o option] [-c SCRIPT [NAME [ARG...]] | -s [ARG...] | FILE [ARG...]]";

extern "C" {
    fn _exit(status: i32) -> !;
}

/// Flush stdio buffers and exit directly via `_exit` without running dynamic
/// linker destructor walks or dropping the top-level shell state.
fn fast_exit(code: i32) -> ! {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    unsafe { _exit(code) }
}

/// Decode raw `argv` bytes directly without going through `OsString` or
/// `libstd`'s pre-`main` `/proc/self/maps` + `sigaltstack` initialization.
#[cfg(not(test))]
unsafe fn decode_argv(argc: i32, argv: *const *const u8) -> Vec<String> {
    let n = argc.max(0) as usize;
    let mut out = Vec::with_capacity(n);
    if argv.is_null() {
        return out;
    }
    for idx in 0..n {
        let p = *argv.add(idx);
        if p.is_null() {
            break;
        }
        let bytes = std::ffi::CStr::from_ptr(p.cast()).to_bytes();
        out.push(zrsh::bytes::decode(bytes));
    }
    out
}

#[cfg(not(test))]
#[no_mangle]
unsafe extern "C" fn main(argc: i32, argv: *const *const u8) -> i32 {
    zrsh::exec::ignore_sigpipe();
    let args = unsafe { decode_argv(argc, argv) };
    run_cli(args)
}

#[cfg_attr(test, allow(dead_code))]
fn run_cli(args: Vec<String>) -> ! {
    let mut opts = Options::default();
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
                fast_exit(0);
            }
            "--help" | "-h" => {
                println!("{}", USAGE);
                fast_exit(0);
            }
            "--" | "-" => break,
            _ if arg.len() > 1 && (arg.starts_with('-') || arg.starts_with('+')) && !arg.starts_with("--") => {
                let enable = arg.starts_with('-');
                for c in arg[1..].chars() {
                    monitor_given |= c == 'm';
                    let flag = match c {
                        'c' => Some(&mut command),
                        's' => Some(&mut opts.stdin),
                        'i' => Some(&mut opts.interactive),
                        'l' => None, // login shell: no profile files to read
                        'o' => {
                            let Some(name) = args.get(i) else {
                                eprintln!("zrsh: -o: option requires an argument");
                                fast_exit(2);
                            };
                            i += 1;
                            monitor_given |= name == "monitor";
                            edit_given |= name == "vi" || name == "emacs";
                            // One editing mode at a time (POSIX `set -o vi`).
                            match (name.as_str(), enable) {
                                ("vi", true) => opts.emacs = false,
                                ("emacs", true) => opts.vi = false,
                                _ => {}
                            }
                            let Some(flag) = opts.by_name(name) else {
                                eprintln!("zrsh: {}: invalid option name", name);
                                fast_exit(2);
                            };
                            Some(flag)
                        }
                        _ => match opts.by_letter(c) {
                            Some(flag) => Some(flag),
                            None => {
                                eprintln!("zrsh: -{}: invalid option", c);
                                fast_exit(2);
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
                fast_exit(2);
            }
            _ => {
                i -= 1;
                break;
            }
        }
    }
    let mut operands = args[i..].iter().cloned();
    let profiling = profile || zrsh::exec::raw_env_has("ZRSH_PROFILE");
    // POSIX: interactive with -i, or with no operands and both stdin and
    // stderr on a terminal. Job control is then on by default.
    let stdin_script = !command && (opts.stdin || operands.len() == 0);
    if stdin_script && operands.len() == 0 && std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
        opts.interactive = true;
    }
    if opts.interactive && !monitor_given {
        opts.monitor = true;
    }
    // Interactive shells edit lines in emacs mode unless told otherwise.
    if opts.interactive && !edit_given {
        opts.emacs = true;
    }

    let arg0 = || args.first().cloned().unwrap_or_else(|| "zrsh".to_string());

    // $0 is the command name after -c's string, else the script, else argv[0].
    let (src, script) = if command {
        let Some(src) = operands.next() else {
            eprintln!("zrsh: -c: option requires an argument");
            fast_exit(2);
        };
        (src, operands.next().unwrap_or_else(arg0))
    } else if stdin_script {
        opts.stdin = true;
        if !parse_only && !profiling {
            let mut shell = Shell::default();
            shell.opts = opts;
            shell.script = arg0();
            let script_args: Vec<String> = operands.collect();
            fast_exit(shell.run_stdin(&script_args));
        }
        let mut src = Vec::new();
        if let Err(e) = std::io::stdin().read_to_end(&mut src) {
            eprintln!("zrsh: cannot read stdin: {}", e);
            fast_exit(1);
        }
        (zrsh::bytes::decode_vec(src), arg0())
    } else {
        let file = operands.next().unwrap();
        match std::fs::read(&*zrsh::bytes::os(&file)) {
            Ok(s) => (zrsh::bytes::decode_vec(s), file),
            Err(e) => {
                eprintln!("zrsh: cannot read {}: {}", file, e);
                fast_exit(if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 });
            }
        }
    };

    if parse_only {
        let started = Instant::now();
        let program = match parse(&src) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("zrsh: parse error: {}", err.message);
                fast_exit(2); // POSIX shells report syntax errors with status 2
            }
        };
        let parse_ns = started.elapsed().as_nanos();
        println!("zrsh: parsed program with {} statements", program.stmts.len());
        for (n, stmt) in program.stmts.iter().enumerate() {
            println!("  [{}] {}", n, stmt.name());
        }
        if profile {
            println!("parse: {} us", parse_ns / 1_000);
        }
        fast_exit(0);
    }

    let script_args: Vec<String> = operands.collect();
    let mut shell = Shell::default();
    shell.opts = opts;
    shell.script = script;
    shell.sync_monitor(); // `zrsh -m`

    if !profiling {
        // Line by line, so aliases defined in the script apply to later lines.
        fast_exit(shell.run_script(&src, &script_args));
    }

    let started = Instant::now();
    let program = match parse(&src) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("zrsh: parse error: {}", err.message);
            fast_exit(2);
        }
    };
    let parse_ns = started.elapsed().as_nanos();
    shell.profile.parse_ns = parse_ns;
    let status = shell.run(&program, &script_args);
    if profiling {
        eprint!("{}", shell.profile.report());
    }
    fast_exit(status);
}
