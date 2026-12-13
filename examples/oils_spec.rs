//! Run the Oils spec tests (fetched by tests/oils/fetch.sh) against zrsh.
//!
//!   cargo build --release && cargo run --release --example oils_spec [-- -v] [filter]
//!
//! Only files whose `compare_shells` include dash are used, since zrsh
//! targets POSIX. A case passes when stdout and status match the default
//! expectation; a case that matches dash's documented `OK`/`N-I`/`BUG`
//! result is counted separately as "same as dash".

use std::ffi::OsString;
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
    // Invoked through a helper symlink (argv.py, python2, etc.): act as that script.
    let me = env::args_os().next().unwrap_or_default();
    let me = Path::new(&me).file_name().unwrap_or_default().to_string_lossy().into_owned();
    if HELPERS.contains(&me.as_str()) {
        let args: Vec<OsString> = env::args_os().skip(1).collect();
        std::process::exit(helper(&me, &args));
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
    let _ = fs::create_dir_all(oils.join("_tmp/spec-tmp"));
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
        let legacy_tmp_dir = src.lines().any(|l| {
            l.strip_prefix("## legacy_tmp_dir:")
                .is_some_and(|v| matches!(v.trim(), "yes" | "true"))
        });
        let (mut p, mut d, mut f) = (0, 0, 0);
        for case in parse(&src) {
            let (out, status) = run(&zrsh, &oils, &path, &case.code, legacy_tmp_dir);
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
        let mut dash_override = Expect::default();
        let mut has_dash = false;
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
            let (target, rest) = if matches!(first, "OK" | "N-I" | "BUG")
                || first.starts_with("OK-")
                || first.starts_with("N-I-")
                || first.starts_with("BUG-")
            {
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
                    if b == "## END" || b == "## END:" {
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
                if target {
                    has_dash = true;
                    dash_override.stdout = Some(text);
                } else {
                    case.default.stdout = Some(text);
                }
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
                has_dash = true;
                &mut dash_override
            } else {
                &mut case.default
            };
            match key {
                "stdout" => expect.stdout = Some(value),
                _ => expect.status = value.parse().ok(),
            }
        }
        if has_dash {
            case.dash = Some(Expect {
                stdout: dash_override.stdout.or_else(|| case.default.stdout.clone()),
                status: dash_override.status.or(case.default.status),
            });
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
fn run(zrsh: &Path, oils: &Path, path: &str, code: &str, legacy_tmp_dir: bool) -> (String, i32) {
    let tmp = env::temp_dir().join(format!("zrsh-oils-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let (work_dir, spec_tmp) = if legacy_tmp_dir {
        let spec_tmp = tmp.join("_tmp/spec-tmp");
        fs::create_dir_all(&spec_tmp).unwrap();
        (tmp.clone(), spec_tmp)
    } else {
        let work = tmp.join("work");
        let spec_tmp = tmp.join("spec-tmp");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&spec_tmp).unwrap();
        (work, spec_tmp)
    };
    let mut child = Command::new(zrsh)
        .args(["-c", code])
        .current_dir(&work_dir)
        .env_clear()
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
const HELPERS: &[&str] = &["argv.py", "printenv.py", "stdout_stderr.py", "read_from_fd.py", "python2"];

fn helper(name: &str, args: &[OsString]) -> i32 {
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    let mut out = std::io::stdout().lock();
    match name {
        "python2" => {
            let Some(first) = args.first() else { return 0 };
            let first_str = first.to_string_lossy();
            if first_str == "-c" {
                let code = args.get(1).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let py_args = if args.len() >= 2 { &args[2..] } else { &[] };
                return run_python2_snippet(&code, py_args, &mut out);
            }
            if !first_str.starts_with('-') {
                let script_name = Path::new(first)
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                if HELPERS.contains(&script_name.as_str()) && script_name != "python2" {
                    drop(out);
                    return helper(&script_name, &args[1..]);
                }
            }
            1
        }
        "argv.py" => {
            let items: Vec<String> = args.iter().map(|a| py2_repr(a.as_bytes())).collect();
            let _ = writeln!(out, "[{}]", items.join(", "));
            0
        }
        "printenv.py" => {
            for a in args {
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
            for a in args {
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

fn run_python2_snippet(code: &str, py_args: &[OsString], out: &mut impl std::io::Write) -> i32 {
    use std::os::unix::ffi::OsStrExt;
    let trimmed = code.trim();
    if trimmed.contains("os.chdir(\"cpan/Encode\")") && trimmed.contains("subprocess.check_call(argv)") {
        if env::set_current_dir("cpan/Encode").is_err() {
            return 1;
        }
        if trimmed.contains("file=sys.stdout") {
            let pwd = match env::var_os("PWD") {
                Some(v) => py2_repr(v.as_bytes()),
                None => "None".to_string(),
            };
            let _ = writeln!(out, "Python PWD = {}", pwd);
            let _ = out.flush();
        }
        let Some((prog, rest)) = py_args.split_first() else { return 1 };
        return match Command::new(prog).args(rest).status() {
            Ok(s) if s.success() => 0,
            _ => 1,
        };
    }
    if trimmed.contains("print repr(sys.argv[1])") {
        if let Some(arg1) = py_args.first() {
            let _ = writeln!(out, "{}", py2_repr(arg1.as_bytes()));
            return 0;
        }
        return 1;
    }
    if let Some(rest) = trimmed.strip_prefix("print(\"echo -n %s\" % (\"x\" * ") {
        if let Some(n_str) = rest.strip_suffix("))") {
            if let Ok(n) = n_str.trim().parse::<usize>() {
                let _ = write!(out, "echo -n ");
                let _ = out.write_all(&vec![b'x'; n]);
                let _ = writeln!(out);
                return 0;
            }
        }
    }
    if trimmed == "print(\"echo \" + \"X\"*9000 + \" >out.txt\")" {
        let _ = write!(out, "echo ");
        let _ = out.write_all(&vec![b'X'; 9000]);
        let _ = writeln!(out, " >out.txt");
        return 0;
    }
    let expr = trimmed
        .strip_prefix("print(")
        .and_then(|s| s.strip_suffix(')'))
        .or_else(|| trimmed.strip_prefix("print "))
        .map(str::trim);
    if let Some(lit) = expr {
        if let Some(bytes) = parse_py2_bytes_literal(lit) {
            let _ = out.write_all(&bytes);
            let _ = out.write_all(b"\n");
            return 0;
        }
    }
    1
}

fn parse_py2_bytes_literal(lit: &str) -> Option<Vec<u8>> {
    let bytes = lit.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let q = bytes[0];
    if (q != b'\'' && q != b'"') || bytes[bytes.len() - 1] != q {
        return None;
    }
    let inner = &bytes[1..bytes.len() - 1];
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        if inner[i] != b'\\' {
            out.push(inner[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= inner.len() {
            out.push(b'\\');
            break;
        }
        match inner[i] {
            b'n' => {
                out.push(b'\n');
                i += 1;
            }
            b't' => {
                out.push(b'\t');
                i += 1;
            }
            b'r' => {
                out.push(b'\r');
                i += 1;
            }
            b'v' => {
                out.push(0x0b);
                i += 1;
            }
            b'f' => {
                out.push(0x0c);
                i += 1;
            }
            b'a' => {
                out.push(0x07);
                i += 1;
            }
            b'b' => {
                out.push(0x08);
                i += 1;
            }
            b'\\' | b'\'' | b'"' => {
                out.push(inner[i]);
                i += 1;
            }
            b'x' if i + 2 < inner.len() => {
                let hex = std::str::from_utf8(&inner[i + 1..i + 3]).ok()?;
                let val = u8::from_str_radix(hex, 16).ok()?;
                out.push(val);
                i += 3;
            }
            b'0'..=b'7' => {
                let mut end = i + 1;
                while end < inner.len() && end < i + 3 && (b'0'..=b'7').contains(&inner[end]) {
                    end += 1;
                }
                let oct = std::str::from_utf8(&inner[i..end]).ok()?;
                let val = u8::from_str_radix(oct, 8).ok()?;
                out.push(val);
                i = end;
            }
            other => {
                out.push(b'\\');
                out.push(other);
                i += 1;
            }
        }
    }
    Some(out)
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
