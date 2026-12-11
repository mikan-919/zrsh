//! Run the Oils spec tests (fetched by tests/oils/fetch.sh) against zrsh.
//!
//!   cargo build --release && cargo run --release --example oils_spec [-- -v] [filter]
//!
//! Only files whose `compare_shells` include dash are used, since zrsh
//! targets POSIX. A case passes when stdout and status match the default
//! expectation; a case that matches dash's documented `OK`/`N-I`/`BUG`
//! result is counted separately as "same as dash".

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

#[derive(Default, Clone)]
struct Expect {
    stdout: Option<String>,
    status: Option<i32>,
}

struct Case {
    name: String,
    code: String,
    default: Expect,
    dash: Option<Expect>,
}

fn main() {
    // Invoked through a helper symlink (argv.py etc.): act as that script.
    let me = env::args_os().next().unwrap_or_default();
    let me = Path::new(&me).file_name().unwrap_or_default().to_string_lossy().into_owned();
    if HELPERS.contains(&me.as_str()) {
        std::process::exit(helper(&me));
    }
    let args: Vec<String> = env::args().skip(1).collect();
    let verbose = args.iter().any(|a| a == "-v");
    let filter = args.iter().find(|a| !a.starts_with('-')).cloned().unwrap_or_default();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let oils = root.join("target/oils");
    let zrsh = env::var("ZRSH").map(PathBuf::from).unwrap_or_else(|_| {
        let exe = env::current_exe().unwrap();
        exe.parent().unwrap().parent().unwrap().join("zrsh")
    });
    if !oils.join("spec").is_dir() || !zrsh.is_file() {
        eprintln!("need {} (tests/oils/fetch.sh) and {} (cargo build)", oils.display(), zrsh.display());
        std::process::exit(2);
    }
    let mut files: Vec<PathBuf> = fs::read_dir(oils.join("spec"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().ends_with(".test.sh") && p.to_string_lossy().contains(&filter))
        .collect();
    let helpers = oils.join("zrsh-helpers");
    let _ = fs::create_dir_all(&helpers);
    for h in HELPERS {
        let _ = fs::remove_file(helpers.join(h));
        std::os::unix::fs::symlink(env::current_exe().unwrap(), helpers.join(h)).unwrap();
    }
    // The Python helpers are stood in for; spec/bin has a few plain scripts too.
    let path = format!("{}:{}:{}", helpers.display(), oils.join("spec/bin").display(), env::var("PATH").unwrap_or_default());
    files.sort();
    let (mut pass, mut like_dash, mut fail) = (0, 0, 0);
    for file in files {
        let src = fs::read_to_string(&file).unwrap();
        let shells = src.lines().find_map(|l| l.strip_prefix("## compare_shells:")).unwrap_or("");
        if !shells.split_whitespace().any(|s| s == "dash") {
            continue;
        }
        let (mut p, mut d, mut f) = (0, 0, 0);
        for case in parse(&src) {
            let (out, status) = run(&zrsh, &oils, &path, &case.code);
            let ok = |e: &Expect| {
                e.stdout.as_ref().is_none_or(|s| *s == out) && e.status.unwrap_or(0) == status
            };
            if ok(&case.default) {
                p += 1;
            } else if case.dash.as_ref().is_some_and(ok) {
                d += 1;
            } else {
                f += 1;
                if verbose {
                    println!(
                        "FAIL {} :: {}\n  expected status {} stdout {:?}\n  got      status {} stdout {:?}",
                        file.file_name().unwrap().to_string_lossy(),
                        case.name,
                        case.default.status.unwrap_or(0),
                        case.default.stdout.as_deref().unwrap_or("<any>"),
                        status,
                        out
                    );
                }
            }
        }
        println!("{:<34} pass {:>3}  same-as-dash {:>3}  fail {:>3}", file.file_name().unwrap().to_string_lossy(), p, d, f);
        pass += p;
        like_dash += d;
        fail += f;
    }
    println!("TOTAL pass {} same-as-dash {} fail {}", pass, like_dash, fail);
}

/// Split a spec file into cases. Metadata lines start with `## `.
fn parse(src: &str) -> Vec<Case> {
    let mut cases = Vec::new();
    let mut lines = src.lines().peekable();
    while let Some(line) = lines.next() {
        let Some(name) = line.strip_prefix("#### ") else { continue };
        let mut case = Case { name: name.to_string(), code: String::new(), default: Expect::default(), dash: None };
        while let Some(&l) = lines.peek() {
            if l.starts_with("#### ") {
                break;
            }
            lines.next();
            // Like Oils' sh_spec.py: other lines starting with `#` are
            // comments, in the code and in expected-output blocks alike.
            if is_comment(l) {
                continue;
            }
            let Some(meta) = l.strip_prefix("## ") else {
                case.code.push_str(l);
                case.code.push('\n');
                continue;
            };
            // `## [OK|N-I|BUG shells] key: value` or `... STDOUT:` block.
            let mut words = meta.splitn(3, ' ');
            let first = words.next().unwrap_or("");
            let (target, rest) = if matches!(first, "OK" | "N-I" | "BUG") || first.starts_with("OK-") || first.starts_with("BUG-") {
                let shells = words.next().unwrap_or("");
                let target = if shells.split('/').any(|s| s == "dash") { Some(true) } else { None };
                (target, words.next().unwrap_or("").to_string())
            } else {
                (Some(false), meta.to_string())
            };
            // `STDOUT:` / `STDERR:` blocks end at `## END` or at the next `## ` line.
            if rest.trim_end().ends_with(':') && !rest.trim_end().contains(": ") {
                let mut text = String::new();
                while let Some(&b) = lines.peek() {
                    if b == "## END" {
                        lines.next();
                        break;
                    }
                    if b.starts_with("## ") || b.starts_with("#### ") {
                        break;
                    }
                    lines.next();
                    if is_comment(b) {
                        continue;
                    }
                    text.push_str(b);
                    text.push('\n');
                }
                if rest.trim_end() != "STDOUT:" {
                    continue;
                }
                let Some(target) = target else { continue };
                let expect = if target { case.dash.get_or_insert_with(|| case.default.clone()) } else { &mut case.default };
                expect.stdout = Some(text);
                continue;
            }
            if let (Some(false), Some(code)) = (target, rest.strip_prefix("code: ")) {
                case.code = format!("{}\n", code);
                continue;
            }
            let value = if let Some(v) = rest.strip_prefix("stdout: ") {
                Some(("stdout", format!("{}\n", v)))
            } else if let Some(v) = rest.strip_prefix("stdout-json: ") {
                Some(("stdout", json_string(v.trim())))
            } else {
                rest.strip_prefix("status: ").map(|v| ("status", v.trim().to_string()))
            };
            let (Some(target), Some((key, value))) = (target, value) else { continue };
            let expect = if target {
                case.dash.get_or_insert_with(|| case.default.clone())
            } else {
                &mut case.default
            };
            match key {
                "stdout" => expect.stdout = Some(value),
                _ => expect.status = value.parse().ok(),
            }
        }
        cases.push(case);
    }
    cases
}

fn is_comment(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with('#') && !t.starts_with("##")
}

fn json_string(s: &str) -> String {
    let inner = s.trim_matches('"');
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                out.extend(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32));
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// Run one case with `zrsh -c` in a fresh temp dir, 5 s timeout.
fn run(zrsh: &Path, oils: &Path, path: &str, code: &str) -> (String, i32) {
    let tmp = env::temp_dir().join(format!("zrsh-oils-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    // Cases expect `_tmp/` in the working directory and $TMP below it.
    let spec_tmp = tmp.join("_tmp/spec-tmp");
    fs::create_dir_all(&spec_tmp).unwrap();
    let mut child = Command::new(zrsh)
        .args(["-c", code])
        .current_dir(&tmp)
        .env("SH", zrsh)
        .env("TMP", &spec_tmp)
        .env("REPO_ROOT", oils)
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout, &mut buf);
        buf
    });
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            // Killed by signal N: -N, as Python reports it to sh_spec.py.
            break s.code().unwrap_or_else(|| -std::os::unix::process::ExitStatusExt::signal(&s).unwrap_or(0));
        }
        if start.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            break -1;
        }
        thread::sleep(Duration::from_millis(2));
    };
    let out = reader.join().unwrap_or_default();
    let _ = fs::remove_dir_all(&tmp);
    (String::from_utf8_lossy(&out).into_owned(), status)
}

/// Stand-ins for the Python 2 helpers in oils/spec/bin (no Python needed).
const HELPERS: &[&str] = &["argv.py", "printenv.py", "stdout_stderr.py", "read_from_fd.py"];

fn helper(name: &str) -> i32 {
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    let args: Vec<std::ffi::OsString> = env::args_os().skip(1).collect();
    let mut out = std::io::stdout().lock();
    match name {
        "argv.py" => {
            let items: Vec<String> = args.iter().map(|a| py2_repr(a.as_bytes())).collect();
            let _ = writeln!(out, "[{}]", items.join(", "));
            0
        }
        "printenv.py" => {
            for a in &args {
                match env::var_os(a) {
                    Some(v) => {
                        let _ = out.write_all(v.as_bytes());
                        let _ = writeln!(out);
                    }
                    None => {
                        let _ = writeln!(out, "None");
                    }
                }
            }
            0
        }
        "stdout_stderr.py" => {
            let arg = |i: usize, d: &str| args.get(i).map(|a| a.to_string_lossy().into_owned()).unwrap_or_else(|| d.into());
            let _ = writeln!(out, "{}", arg(0, "STDOUT"));
            eprintln!("{}", arg(1, "STDERR"));
            arg(2, "0").parse().unwrap_or(0)
        }
        _ => {
            for a in &args {
                let fd: i32 = a.to_string_lossy().parse().unwrap_or(-1);
                let mut buf = [0u8; 1024];
                let file = std::mem::ManuallyDrop::new(unsafe { <fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) });
                match std::io::Read::read(&mut &*file, &mut buf) {
                    Ok(n) => {
                        let _ = write!(out, "{}: ", fd);
                        let _ = out.write_all(&buf[..n]);
                    }
                    Err(e) => {
                        eprintln!("FATAL: Error reading from fd {}: {}", fd, e);
                        return 1;
                    }
                }
            }
            0
        }
    }
}

/// Python 2 `repr()` of a byte string.
fn py2_repr(s: &[u8]) -> String {
    let quote = if s.contains(&b'\'') && !s.contains(&b'"') { '"' } else { '\'' };
    let mut out = String::from(quote);
    for &b in s {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\t' => out.push_str("\\t"),
            b'\r' => out.push_str("\\r"),
            _ if b == quote as u8 => {
                out.push('\\');
                out.push(quote);
            }
            0x20..=0x7e => out.push(b as char),
            _ => out.push_str(&format!("\\x{:02x}", b)),
        }
    }
    out.push(quote);
    out
}
