//! Interactive mode and stdin scripts, driven through pipes. Each shell runs
//! in a new session (`setsid`), so it has no controlling terminal even when
//! the tests run in one.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

extern "C" {
    fn setsid() -> i32;
}

fn zrsh(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zrsh"));
    cmd.args(args)
        .env("ENV", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            setsid();
            Ok(())
        });
    }
    cmd
}

/// Run with `input` on stdin: (status, stdout, stderr).
fn run(args: &[&str], input: &str) -> (i32, String, String) {
    let mut child = zrsh(args).spawn().unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    finish(child)
}

fn finish(child: Child) -> (i32, String, String) {
    let out = child.wait_with_output().unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (out.status.code().unwrap_or(-1), text(&out.stdout), text(&out.stderr))
}

fn signal(child: &Child, sig: &str) {
    Command::new("kill").args([sig, &child.id().to_string()]).status().unwrap();
}

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

#[test]
fn continuation_prompts_and_syntax_errors() {
    let input = "if true\nthen echo yes\nfi\nfi\necho ok $?\necho 'a\nb'\ncat <<E\nhd\nE\necho x |\ncat\necho a \\\nb\necho \"$-\"\n";
    let (status, out, err) = run(&["-i"], input);
    assert_eq!(status, 0);
    assert_eq!(out, "yes\nok 2\na\nb\nhd\nx\na b\nims\n");
    assert!(err.starts_with("$ > > "), "{err}");
    assert!(err.contains("parse error"), "{err}");
}

/// `emacs` is on in interactive shells only; `vi` and `emacs` exclude each
/// other.
#[test]
fn editing_mode_options() {
    let (_, out, _) = run(&["-c", "set -o | grep -E '^(emacs|vi) '"], "");
    assert_eq!(out, "emacs          off\nvi             off\n");
    let (_, out, _) = run(&["-i"], "set -o | grep -E '^(emacs|vi) '\nset -o vi; set +o | grep -E 'emacs|vi$'\nset -o emacs; set +o vi; set +o | grep vi\n");
    assert_eq!(out, "emacs          on\nvi             off\nset +o emacs\nset -o vi\nset +o vi\n");
}

/// POSIX PS1: `!` is the history number of the next command, `!!` a `!`.
#[test]
fn ps1_shows_the_next_history_number() {
    let (_, out, err) = run(&["-i"], "PS1='<!!!>'\necho x\necho x\n");
    assert_eq!(out, "x\nx\n");
    assert!(err.ends_with("<!2><!3><!3>"), "{err}");
}

#[test]
fn errors_return_to_the_prompt() {
    // Special builtin and expansion errors abandon the command line only;
    // `exit` still exits, and the PS1 default is expanded.
    let input = "shift 5; echo not-reached\nset -o bogus\necho st=$?\necho ${x?boom}\nPS1='[$x]'; x=1\necho alive\nexit 3\necho no\n";
    let (status, out, err) = run(&["-i"], input);
    assert_eq!((status, out.as_str()), (3, "st=2\nalive\n"));
    assert!(err.contains("boom") && err.contains("[1]"), "{err}");
}

#[test]
fn env_file_is_sourced() {
    let dir = std::env::temp_dir().join(format!("zrsh-test-{}-rc", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("xdg/zrsh")).unwrap();
    let env = dir.join("custom_env");
    std::fs::write(&env, "alias hi='echo from-env'\n").unwrap();
    std::fs::write(dir.join(".zrshrc"), "alias hi='echo from-zrshrc'\n").unwrap();
    std::fs::write(dir.join("xdg/zrsh/rc"), "alias hi='echo from-xdg'\n").unwrap();

    // 1. Explicit `$ENV` wins over `~/.zrshrc`.
    let mut child = zrsh(&["-i"])
        .env("HOME", &dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("ENV", "${ENVFILE}")
        .env("ENVFILE", &env)
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"hi\n").unwrap();
    assert_eq!(finish(child).1, "from-env\n");

    // 2. When `ENV` is unset, `~/.zrshrc` is sourced in interactive mode.
    let mut child = zrsh(&["-i"])
        .env_remove("ENV")
        .env("HOME", &dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"hi\n").unwrap();
    assert_eq!(finish(child).1, "from-zrshrc\n");

    // 3. When `~/.zrshrc` is absent and `ENV` is unset, `$XDG_CONFIG_HOME/zrsh/rc` is sourced.
    std::fs::remove_file(dir.join(".zrshrc")).unwrap();
    let mut child = zrsh(&["-i"])
        .env_remove("ENV")
        .env("HOME", &dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"hi\n").unwrap();
    assert_eq!(finish(child).1, "from-xdg\n");

    // 4. Non-interactive scripts never read `~/.zrshrc` or `$XDG_CONFIG_HOME/zrsh/rc`.
    let mut child = zrsh(&["-c", "alias"])
        .env_remove("ENV")
        .env("HOME", &dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .spawn()
        .unwrap();
    child.stdin.take();
    assert_eq!(finish(child).1, "");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ctrl_c_returns_to_the_prompt() {
    let mut child = zrsh(&["-i"]).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    pause(100);
    signal(&child, "-INT"); // while reading: the line is dropped
    stdin.write_all(b"echo one $?\nwhile :; do :; done\n").unwrap();
    pause(200);
    signal(&child, "-INT"); // in a loop running in the shell
    stdin.write_all(b"echo two $?\n").unwrap();
    signal(&child, "-TERM"); // ignored
    pause(100);
    drop(stdin);
    let (status, out, _) = finish(child);
    assert_eq!((status, out.as_str()), (0, "one 130\ntwo 130\n"));
}

#[test]
fn finished_jobs_are_reported_before_the_prompt() {
    let mut child = zrsh(&["-i"]).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"sleep 0.1 | sleep 0.1 &\n").unwrap();
    pause(400);
    stdin.write_all(b"\njobs; echo listed\n").unwrap(); // a new prompt reports it
    drop(stdin);
    let (_, out, err) = finish(child);
    assert_eq!(out, "listed\n", "the Done job was already reported and removed");
    assert!(err.contains("[1] ") && err.contains("Done                       sleep 0.1 | sleep 0.1\n"), "{err}");
}

/// `set -b`: a job that ends while a foreground command runs is reported at
/// once, not before the next prompt.
#[test]
fn notify_reports_jobs_at_once() {
    let input = "exec 2>&1\nset -b\nsleep 0.2 & sleep 1; echo after\nset +b\nsleep 0.2 & sleep 1; echo later\n";
    let (_, out, _) = run(&["-i"], input);
    let at = |s: &str| out.find(s).unwrap_or_else(|| panic!("no {s:?} in {out:?}"));
    assert!(at("Done") < at("after"), "{out:?}");
    assert!(at("later") < out.rfind("Done").unwrap(), "{out:?}");
}

/// POSIX MAIL / MAILPATH: a mail file that was created or modified is
/// reported before the next primary prompt (each prompt with MAILCHECK=0).
#[test]
fn mail_files_are_watched() {
    let dir = std::env::temp_dir().join(format!("zrsh-mail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let d = dir.to_str().unwrap();
    let input = format!(
        "MAILCHECK=0 MAIL={d}/box\n: >{d}/box\necho a\ntouch -d 2001-01-01 {d}/box\nx=hi MAILPATH='{d}/b\\%x%got $x'\n: >'{d}/b%x'\necho b\n"
    );
    let (_, out, err) = run(&["-i"], &input);
    assert_eq!(out, "a\nb\n");
    assert_eq!(err.matches("box に新しいメールがあります").count(), 2, "{err}");
    assert!(err.contains("got hi\n"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stdin_script_leaves_the_rest_of_stdin_to_commands() {
    let script = "read x\nhello\necho got $x\nhead -n 1\nrest\necho end\n";
    assert_eq!(run(&[], "read x\nhello\necho got $x\n").1, "got hello\n");
    // A seekable file is read in blocks; the offset is moved back, so even
    // `head`, which reads blocks, sees only the line after it.
    let file = format!("/tmp/zrsh-test-{}-stdin", std::process::id());

    std::fs::write(&file, script).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_zrsh")).arg("-s").stdin(std::fs::File::open(&file).unwrap()).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "got hello\nrest\nend\n");
    // A syntax error still ends a script, after the lines before it ran.
    let (status, out, _) = run(&[], "echo a\nif\necho b\n");
    assert_eq!((status, out.as_str()), (2, "a\n"));
}

#[test]
fn jobs_track_every_process() {
    // `kill %1` without job control reaches every stage, not one subshell.
    let marker = format!("7.{}", std::process::id());
    let script = format!(
        "sleep {marker}1 | sleep {marker}2 & sleep 0.1; kill %1; wait %1; echo st=$?\n\
         set -o pipefail; (exit 3) | true & wait $!; echo pipefail=$?\n\
         set +o pipefail; (exit 3) | true & wait %%; echo last=$?\n"
    );
    let (_, out, _) = run(&["-c", &script], "");
    assert_eq!(out, "st=143\npipefail=3\nlast=0\n");
    pause(100);
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let cmdline = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
        assert!(!String::from_utf8_lossy(&cmdline).contains(&marker), "a stage survived kill %1");
    }
}

#[test]
fn stopped_jobs_and_refused_ctrl_z() {
    // Under `set -m` a top-level command that stops becomes a job (148);
    // one started by a function running in the shell is continued.
    let script = "f() { sh -c 'kill -STOP $$'; echo cont=$?; }; f\n\
                  sh -c 'kill -STOP $$'; echo st=$?\n\
                  jobs; kill -CONT %1; wait %1; echo w=$?\n";
    let (_, out, err) = run(&["-m", "-c", script], "");
    assert_eq!(out, "cont=0\nst=148\n[1] + Stopped                    sh -c 'kill -STOP $$'\nw=0\n");
    assert_eq!(err, "[1] + Stopped                    sh -c 'kill -STOP $$'\n");
    // SIGTSTP while the shell runs a function: refused, and it goes on.
    let child = zrsh(&["-m", "-c", "f() { sleep 0.4; echo done; }; f"]).spawn().unwrap();
    pause(150);
    signal(&child, "-TSTP");
    let (status, out, err) = finish(child);
    assert_eq!((status, out.as_str()), (0, "done\n"));
    assert!(err.contains("中断できません"), "{err}");
}

#[test]
fn eof_with_stopped_jobs_warns_once() {
    let mut child = zrsh(&["-i"]).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"sh -c 'kill -STOP $$'\n").unwrap();
    drop(stdin);
    let (_, _, err) = finish(child);
    assert_eq!(err.matches("停止中のジョブがあります").count(), 1, "{err}");
}

type PtyBuf = Arc<(Mutex<(Vec<u8>, bool)>, Condvar)>;

/// Interactive `zrsh` on a real terminal through util-linux `script`, with a
/// background reader so inputs synchronize on prompts instead of fixed sleeps.
struct Pty {
    child: Child,
    stdin: Option<ChildStdin>,
    out: PtyBuf,
    stderr: Option<std::thread::JoinHandle<Vec<u8>>>,
    pos: usize,
}

impl Pty {
    fn spawn(cwd: Option<&Path>, histfile: &Path) -> Option<Self> {
        let probe = Command::new("script")
            .env_remove("SHELL")
            .args(["-qec", "true", "/dev/null"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !probe.is_ok_and(|s| s.success()) {
            eprintln!("skipped: no util-linux script");
            return None;
        }
        let mut cmd = Command::new("script");
        cmd.args(["-qec", env!("CARGO_BIN_EXE_zrsh"), "/dev/null"])
            .env_remove("SHELL")
            .env("ENV", "")
            .env_remove("PS1")
            .env_remove("PS2")
            .env_remove("MAIL")
            .env_remove("MAILPATH")
            .env("TERM", "xterm")
            .env("HISTFILE", histfile)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let out = Arc::new((Mutex::new((Vec::new(), false)), Condvar::new()));
        let out_bg = Arc::clone(&out);
        std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) => {
                        let (lock, cvar) = &*out_bg;
                        lock.lock().unwrap().1 = true;
                        cvar.notify_all();
                        break;
                    }
                    Ok(n) => {
                        let (lock, cvar) = &*out_bg;
                        lock.lock().unwrap().0.extend_from_slice(&buf[..n]);
                        cvar.notify_all();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        let (lock, cvar) = &*out_bg;
                        lock.lock().unwrap().1 = true;
                        cvar.notify_all();
                        break;
                    }
                }
            }
        });
        let stderr = Some(std::thread::spawn(move || {
            let mut err = Vec::new();
            let _ = stderr.read_to_end(&mut err);
            err
        }));
        Some(Pty { child, stdin, out, stderr, pos: 0 })
    }

    fn send(&mut self, keys: &str) {
        let stdin = self.stdin.as_mut().expect("pty stdin closed");
        stdin.write_all(keys.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    fn wait_for(&mut self, needle: &str) {
        let nb = needle.as_bytes();
        if nb.is_empty() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let (lock, cvar) = &*self.out;
        let mut state = lock.lock().unwrap();
        loop {
            if let Some(i) = state.0[self.pos..].windows(nb.len()).position(|w| w == nb) {
                self.pos += i + nb.len();
                return;
            }
            if state.1 {
                let unread = String::from_utf8_lossy(&state.0[self.pos..]);
                let full = String::from_utf8_lossy(&state.0);
                panic!("EOF waiting for {needle:?}; unread={unread:?}; full={full:?}");
            }
            let now = Instant::now();
            if now >= deadline {
                let unread = String::from_utf8_lossy(&state.0[self.pos..]);
                let full = String::from_utf8_lossy(&state.0);
                panic!("timed out waiting for {needle:?}; unread={unread:?}; full={full:?}");
            }
            let (next, _) = cvar.wait_timeout(state, deadline - now).unwrap();
            state = next;
        }
    }

    /// Wait for the line editor's fresh prompt (`raw_on()` is active).
    fn prompt(&mut self) {
        self.wait_for("\x1b[7m%\x1b[0m");
        self.wait_for("\r\x1b[2C");
    }

    fn finish(mut self) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        {
            let (lock, cvar) = &*self.out;
            let mut state = lock.lock().unwrap();
            while !state.1 {
                let now = Instant::now();
                if now >= deadline {
                    let full = String::from_utf8_lossy(&state.0);
                    panic!("timed out waiting for PTY exit; full={full:?}");
                }
                let (next, _) = cvar.wait_timeout(state, deadline - now).unwrap();
                state = next;
            }
        }
        self.stdin.take();
        let _ = self.child.wait().unwrap();
        if let Some(h) = self.stderr.take() {
            let _ = h.join();
        }
        let state = self.out.0.lock().unwrap();
        String::from_utf8_lossy(&state.0).into_owned()
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.stdin.take();
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A real terminal, through util-linux `script`; skipped without it.
#[test]
fn terminal_session() {
    let Some(mut pty) = Pty::spawn(None, Path::new("")) else {
        return;
    };
    pty.prompt();
    pty.send("echo flags=$-\r");
    pty.wait_for("flags=ims\r\n");
    pty.prompt();
    pty.send("sleep 3 | cat\r");
    pty.wait_for("\r\n");
    pause(150);
    pty.send("\x1a"); // Ctrl-Z: the job stops
    pty.wait_for("[1] + Stopped                    sleep 3 | cat");
    pty.prompt();
    pty.send("echo st=$?\r");
    pty.wait_for("st=148\r\n");
    pty.prompt();
    pty.send("f() { sleep 1; echo fdone; }; f\r");
    pty.wait_for("\r\n");
    pause(150);
    pty.send("\x1a"); // refused: f runs in the shell
    pty.wait_for("中断できません");
    pty.wait_for("fdone\r\n");
    pty.prompt();
    pty.send("sleep 3\r");
    pty.wait_for("\r\n");
    pause(150);
    pty.send("\x03"); // Ctrl-C kills the foreground job only
    pty.prompt();
    pty.send("echo int=$?; kill %1\r");
    pty.wait_for("int=130\r\n");
    pty.prompt();
    pty.send("exit\r");
    let out = pty.finish();
    for want in ["flags=ims", "[1] + Stopped                    sleep 3 | cat", "st=148", "中断できません", "fdone", "int=130"] {
        assert!(out.contains(want), "missing {want:?} in {out:?}");
    }
}

/// The line editor on a real terminal, through `script` (util-linux); skipped
/// when it is not available. Types a line edited with an arrow key, Tab
/// completion and an up-arrow history recall.
#[test]
fn line_editor_on_a_pty() {
    let dir = std::env::temp_dir().join(format!("zrsh-pty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("uniquefile_abc"), "").unwrap();
    std::fs::write(dir.join("cycle_a"), "").unwrap();
    std::fs::write(dir.join("cycle_b"), "").unwrap();
    let hist = dir.join("hist");
    let Some(mut pty) = Pty::spawn(Some(&dir), &hist) else {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };
    pty.prompt();
    // Left inserts before `z`, End goes back to the end, Tab completes the file.
    pty.send("echo xz\x1b[Dy\x1b[F uniq\t\r");
    pty.wait_for("xyz uniquefile_abc\r\n");
    pty.prompt();
    pty.send("\x1b[A\r");
    pty.wait_for("xyz uniquefile_abc\r\n");
    pty.prompt();
    pty.send("echo $PWD >/dev/null\r");
    pty.wait_for("警告: echo");
    pty.prompt();
    // Alt-P recalls `echo xyz uniquefile_abc ` by prefix; Alt-. inserts last arg of newest entry.
    pty.send("echo x\x1bp\r");
    pty.wait_for("xyz uniquefile_abc\r\n");
    pty.prompt();
    pty.send("echo last=\x1b.\r");
    pty.wait_for("last=uniquefile_abc\r\n");
    pty.prompt();
    // Tab/Shift-Tab inline candidate menu cycling:
    // 1st Tab -> `cycle_`, 2nd Tab -> list, 3rd Tab -> `cycle_a`, 4th Tab -> `cycle_b`, Shift-Tab -> `cycle_a`.
    pty.send("echo m=cyc\t\t\t\t\x1b[Z\r");
    pty.wait_for("m=cycle_a\r\n");
    pty.prompt();
    // Bracketed paste inserts multi-line text atomically without premature execution.
    pty.send("\x1b[200~echo paste_1\necho paste_2\x1b[201~\r");
    pty.wait_for("paste_1\r\npaste_2\r\n");
    pty.prompt();
    // 0-indexed array warning on `${arr[0]}`.
    pty.send("arr=(x)\r");
    pty.prompt();
    pty.send("printf '%s\\n' \"${arr[0]}\"\r");
    pty.wait_for("警告: zrsh の配列は 1 始まりです");
    pty.prompt();
    // History ghost autosuggestion: typing `echo la` shows dim ghost `st=uniquefile_abc`,
    // and pressing Right arrow (`\x1b[C`) accepts the suggestion.
    pty.send("echo la");
    pty.wait_for("\x1b[0;90mst=uniquefile_abc\x1b[0m");
    pty.send("\x1b[C\r");
    pty.wait_for("last=uniquefile_abc\r\n");
    pty.prompt();
    // Alt-F (`\x1bf`) at EOL accepts one word of the ghost suggestion (`echo xy` -> `echo xyz`).
    pty.send("echo xy\x1bf\r");
    pty.wait_for("xyz\r\n");
    pty.prompt();
    // Emacs Ctrl-_ (`\x1f`) undoes Ctrl-W, and Alt-T transposes words (`echo one two` -> `echo two one`).
    pty.send("echo one two\x17\x1f\x1bt\r");
    pty.wait_for("two one\r\n");
    pty.prompt();
    // Programmable `complete` + `bindkey` widget on a real PTY:
    pty.send("_c() { reply=(deploy destroy); }; complete mytool _c; _w() { BUFFER=\"echo [$BUFFER]\"; }; bindkey '^G' _w\r");
    pty.prompt();
    pty.send("mytool dep\t\x07\r");
    pty.wait_for("[mytool deploy ]\r\n");
    pty.prompt();
    pty.send("exit\r");
    let out = pty.finish();
    assert_eq!(out.matches("xyz uniquefile_abc\r\n").count(), 3, "{out:?}");
    assert_eq!(out.matches("last=uniquefile_abc\r\n").count(), 2, "{out:?}");
    assert!(out.contains("xyz\r\n"), "{out:?}");
    assert!(out.contains("two one\r\n"), "{out:?}");
    assert!(out.contains("[mytool deploy ]\r\n"), "{out:?}");
    assert!(out.contains("m=cycle_a\r\n"), "{out:?}");
    assert!(out.contains("paste_1\r\npaste_2\r\n"), "{out:?}");
    assert!(out.contains("警告: echo"), "{out:?}");
    assert!(out.contains("警告: zrsh の配列は 1 始まりです"), "{out:?}");
    let saved = std::fs::read_to_string(&hist).unwrap();
    assert_eq!(
        saved,
        "echo xyz uniquefile_abc \necho $PWD >/dev/null\necho xyz uniquefile_abc \necho last=uniquefile_abc\necho m=cycle_a\necho paste_1\\necho paste_2\narr=(x)\nprintf '%s\\\\n' \"${arr[0]}\"\necho last=uniquefile_abc\necho xyz\necho two one\n_c() { reply=(deploy destroy); }; complete mytool _c; _w() { BUFFER=\"echo [$BUFFER]\"; }; bindkey '^G' _w\necho [mytool deploy ]\nexit\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `set -b` at the prompt: the report goes above the line being typed,
/// which is drawn again and still runs as typed.
#[test]
fn notify_at_the_prompt_on_a_pty() {
    let Some(mut pty) = Pty::spawn(None, Path::new("")) else {
        return;
    };
    pty.prompt();
    pty.send("set -b\r");
    pty.prompt();
    pty.send("sleep 1 &\r");
    pty.wait_for("[1] ");
    pty.prompt();
    pty.send("echo hel");
    pty.wait_for("hel");
    pty.wait_for("Done");
    pty.wait_for("hel");
    pty.send("lo\r");
    pty.wait_for("hello\r\n");
    pty.prompt();
    pty.send("exit\r");
    let out = pty.finish();
    let done = out.find("Done").unwrap_or_else(|| panic!("{out:?}"));
    assert!(out[..done].contains("hel") && out[done..].contains("hel") && out[done..].contains("hello\r\n"), "{out:?}");
}

/// `set -o vi`: insert mode at each prompt, ESC to command mode, history
/// with `k`, and `v` editing the line with `vi` (a function here).
#[test]
fn vi_mode_on_a_pty() {
    let hist = std::env::temp_dir().join(format!("zrsh-pty-vi-{}", std::process::id()));
    let _ = std::fs::remove_file(&hist);
    let Some(mut pty) = Pty::spawn(None, &hist) else {
        return;
    };
    pty.prompt();
    pty.send("set -o vi\r");
    pty.prompt();
    pty.send("echo hello\x1b0wcwbye\x1b\r");
    pty.wait_for("\r\nbye\r\n");
    pty.prompt();
    pty.send("\x1bkA!\r");
    pty.wait_for("\r\nbye!\r\n");
    pty.prompt();
    pty.send("vi() { sed -i s/bye/VI/ \"$1\"; }\r");
    pty.prompt();
    pty.send("echo bye\x1bv");
    pty.wait_for("echo VI\r\nVI\r\n");
    pty.prompt();
    pty.send("exit\r");
    let out = pty.finish();
    for want in ["\r\nbye\r\n", "\r\nbye!\r\n", "echo VI\r\nVI\r\n"] {
        assert!(out.contains(want), "missing {want:?} in {out:?}");
    }
    let saved = std::fs::read_to_string(&hist).unwrap();
    assert_eq!(saved, "set -o vi\necho bye\necho bye!\nvi() { sed -i s/bye/VI/ \"$1\"; }\necho VI\nexit\n");
    let _ = std::fs::remove_file(&hist);
}

/// `set -o ignoreeof` keeps the shell on Ctrl-D; `set -o nolog` keeps
/// function definitions out of the history file.
#[test]
fn ignoreeof_and_nolog_on_a_pty() {
    let hist = std::env::temp_dir().join(format!("zrsh-pty-nolog-{}", std::process::id()));
    let _ = std::fs::remove_file(&hist);
    let Some(mut pty) = Pty::spawn(None, &hist) else {
        return;
    };
    pty.prompt();
    pty.send("set -o ignoreeof -o nolog\r");
    pty.prompt();
    pty.send("\x04");
    pty.wait_for("exit を使って");
    pty.prompt();
    pty.send("f() { echo fn; }\r");
    pty.prompt();
    pty.send("f\r");
    pty.wait_for("fn\r\n");
    pty.prompt();
    pty.send("exit\r");
    let out = pty.finish();
    assert!(out.contains("exit を使って"), "{out:?}");
    assert!(out.contains("fn\r\n"), "{out:?}");
    let saved = std::fs::read_to_string(&hist).unwrap();
    assert_eq!(saved, "set -o ignoreeof -o nolog\nf\nexit\n");
    let _ = std::fs::remove_file(&hist);
}

/// `fc` lists, re-runs and edits the history of an interactive shell, also
/// without the line editor; the line running `fc` is not counted.
#[test]
fn fc_lists_reruns_and_edits_history() {
    let input = "echo one\necho two\nfc -l\nfc -s -2\nfc -ln -1\nfor i in 1 2\ndo echo $i; done\nfc -l -1\nFCEDIT='sed -i s/one/ONE/'\nfc 1\nfc -e false\necho st=$?\n";
    let (status, out, err) = run(&["-i"], input);
    assert_eq!(status, 0, "{err}");
    assert_eq!(
        out,
        "one\ntwo\n1\techo one\n2\techo two\ntwo\n\techo two\n1\n2\n6\tfor i in 1 2\n\tdo echo $i; done\nONE\nst=1\n"
    );
    assert!(err.contains("echo two\n") && err.contains("echo ONE\n"), "{err}");
    let (status, _, err) = run(&["-c", "fc -l"], "");
    assert_eq!(status, 1);
    assert!(err.contains("no command history"), "{err}");
}

#[test]
fn precmd_and_preexec_hooks_preserve_status() {
    let input = "precmd() { echo \"precmd:$?\"; false; }\n\
                 preexec() { echo \"preexec:$1\"; false; }\n\
                 (exit 7)\n\
                 echo \"after:$?\"\n";
    let (status, out, err) = run(&["-i"], input);
    assert_eq!(status, 0, "{err}");
    assert_eq!(
        out,
        "precmd:0\nprecmd:0\npreexec:(exit 7)\nprecmd:7\npreexec:echo \"after:$?\"\nafter:7\nprecmd:0\n"
    );
}

