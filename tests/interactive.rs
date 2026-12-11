//! Interactive mode and stdin scripts, driven through pipes. Each shell runs
//! in a new session (`setsid`), so it has no controlling terminal even when
//! the tests run in one.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

extern "C" {
    fn setsid() -> i32;
}

fn zrsh(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zrsh"));
    cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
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
    let env = format!("/tmp/zrsh-test-{}-env", std::process::id());
    std::fs::write(&env, "alias hi='echo from-env'\n").unwrap();
    let mut child
 = zrsh(&["-i"]).env("ENV", "${ENVFILE}").env("ENVFILE", &env).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"hi\n").unwrap();
    assert_eq!(finish(child).1, "from-env\n");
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

/// A real terminal, through util-linux `script`; skipped without it.
#[test]
fn terminal_session() {
    if Command::new("script").arg("--version").output().is_err() {
        eprintln!("skipped: no `script`");
        return;
    }
    let cmd = format!("{} 2>&1", env!("CARGO_BIN_EXE_zrsh"));
    let mut child = Command::new("script")
        .args(["-qec", &cmd, "/dev/null"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut send = |text: &str, ms: u64| {
        stdin.write_all(text.as_bytes()).unwrap();
        pause(ms);
    };
    send("", 300);
    send("echo flags=$-\n", 200);
    send("sleep 3 | cat\n", 400);
    send("\x1a", 300); // Ctrl-Z: the job stops
    send("echo st=$?\n", 200);
    send("f() { sleep 1; echo fdone; }; f\n", 300);
    send("\x1a", 1200); // refused: f runs in the shell
    send("sleep 3\n", 300);
    send("\x03", 300); // Ctrl-C kills the foreground job only
    send("echo int=$?; kill %1\n", 300);
    send("exit\n", 300);
    drop(stdin);
    let mut out = String::new();
    child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    child.wait().unwrap();
    for want in ["flags=ims", "[1] + Stopped                    sleep 3 | cat", "st=148", "中断できません", "fdone", "int=130"] {
        assert!(out.contains(want), "missing {want:?} in {out:?}");
    }
}

/// The line editor on a real terminal, through `script` (util-linux); skipped
/// when it is not available. Types a line edited with an arrow key, Tab
/// completion and an up-arrow history recall.
#[test]
fn line_editor_on_a_pty() {
    let probe = Command::new("script").args(["-qec", "true", "/dev/null"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    if !probe.is_ok_and(|s| s.success()) {
        eprintln!("skipped: no util-linux script");
        return;
    }
    let dir = std::env::temp_dir().join(format!("zrsh-pty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("uniquefile_abc"), "").unwrap();
    let hist = dir.join("hist");
    let mut child = Command::new("script")
        .args(["-qec", env!("CARGO_BIN_EXE_zrsh"), "/dev/null"])
        .current_dir(&dir)
        .env_remove("SHELL")
        .env("TERM", "xterm")
        .env("HISTFILE", &hist)
        .env_remove("ENV")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // Left inserts before `z`, End goes back to the end, Tab completes the file.
    for keys in ["echo xz\x1b[Dy\x1b[F uniq\t\r", "\x1b[A\r", "echo $PWD >/dev/null\r", "exit\r"] {
        pause(400);
        stdin.write_all(keys.as_bytes()).unwrap();
    }
    pause(400);
    drop(stdin);
    let (_, out, _) = finish(child);
    assert_eq!(out.matches("xyz uniquefile_abc\r\n").count(), 2, "{out:?}");
    assert!(out.contains("警告: echo"), "{out:?}");
    let saved = std::fs::read_to_string(&hist).unwrap();
    assert_eq!(saved, "echo xyz uniquefile_abc \necho $PWD >/dev/null\nexit\n");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `set -b` at the prompt: the report goes above the line being typed,
/// which is drawn again and still runs as typed.
#[test]
fn notify_at_the_prompt_on_a_pty() {
    let probe = Command::new("script").args(["-qec", "true", "/dev/null"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    if !probe.is_ok_and(|s| s.success()) {
        eprintln!("skipped: no util-linux script");
        return;
    }
    let mut child = Command::new("script")
        .args(["-qec", env!("CARGO_BIN_EXE_zrsh"), "/dev/null"])
        .env("TERM", "xterm")
        .env("HISTFILE", "")
        .env_remove("ENV")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // The job ends about 0.6 s after `echo hel` is typed and 0.6 s before `lo`.
    for (keys, ms) in [("set -b\r", 400), ("sleep 1 &\r", 400), ("echo hel", 400), ("lo\r", 1200), ("exit\r", 400)] {
        pause(ms);
        stdin.write_all(keys.as_bytes()).unwrap();
    }
    pause(400);
    drop(stdin);
    let (_, out, _) = finish(child);
    let done = out.find("Done").unwrap_or_else(|| panic!("{out:?}"));
    assert!(out[..done].contains("hel") && out[done..].contains("hel") && out[done..].contains("hello\r\n"), "{out:?}");
}

/// `set -o vi`: insert mode at each prompt, ESC to command mode, history
/// with `k`, and `v` editing the line with `vi` (a function here).
#[test]
fn vi_mode_on_a_pty() {
    let probe = Command::new("script").args(["-qec", "true", "/dev/null"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    if !probe.is_ok_and(|s| s.success()) {
        eprintln!("skipped: no util-linux script");
        return;
    }
    let hist = std::env::temp_dir().join(format!("zrsh-pty-vi-{}", std::process::id()));
    let _ = std::fs::remove_file(&hist);
    let mut child = Command::new("script")
        .args(["-qec", env!("CARGO_BIN_EXE_zrsh"), "/dev/null"])
        .env("TERM", "xterm")
        .env("HISTFILE", &hist)
        .env_remove("ENV")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let keys = ["set -o vi\r", "echo hello\x1b0wcwbye\x1b\r", "\x1bkA!\r", "vi() { sed -i s/bye/VI/ \"$1\"; }\r", "echo bye\x1bv", "exit\r"];
    for k in keys {
        pause(400);
        stdin.write_all(k.as_bytes()).unwrap();
    }
    pause(400);
    drop(stdin);
    let (_, out, _) = finish(child);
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
    let probe = Command::new("script").args(["-qec", "true", "/dev/null"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    if !probe.is_ok_and(|s| s.success()) {
        eprintln!("skipped: no util-linux script");
        return;
    }
    let hist = std::env::temp_dir().join(format!("zrsh-pty-nolog-{}", std::process::id()));
    let _ = std::fs::remove_file(&hist);
    let mut child = Command::new("script")
        .args(["-qec", env!("CARGO_BIN_EXE_zrsh"), "/dev/null"])
        .env("TERM", "xterm")
        .env("HISTFILE", &hist)
        .env_remove("ENV")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for keys in ["set -o ignoreeof -o nolog\r", "\x04", "f() { echo fn; }\r", "f\r", "exit\r"] {
        pause(400);
        stdin.write_all(keys.as_bytes()).unwrap();
    }
    pause(400);
    drop(stdin);
    let (_, out, _) = finish(child);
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
