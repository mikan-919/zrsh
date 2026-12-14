use std::fs;
use zrsh::{parse, Shell};

fn run(src: &str) -> (i32, Shell) {
    let program = parse(src).expect("parse should succeed");
    let mut shell = Shell::default();
    let status = shell.run(&program, &[]);
    (status, shell)
}

fn path(name: &str) -> String {
    format!("/tmp/zrsh-test-{}-{}", std::process::id(), name)
}

#[test]
fn expansion_and_arithmetic() {
    let out = path("expand");
    let _ = fs::remove_file(&out);
    let src = format!(
        "x=world; echo \"hello $x\" > {out}; echo $((2+3)) >> {out}; echo ${{x}} >> {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "hello world\n5\nworld\n");
}

#[test]
fn control_flow() {
    let out = path("flow");
    let _ = fs::remove_file(&out);
    let src = format!(
        "if [ 2 -gt 1 ]; then echo yes > {out}; else echo no > {out}; fi\n\
         for v in a b; do echo $v >> {out}; done\n\
         i=0; while [ $i -lt 2 ]; do echo n$i >> {out}; i=$((i+1)); done"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "yes\na\nb\nn0\nn1\n");
}

#[test]
fn function_and_pipeline_builtin() {
    let out = path("func");
    let _ = fs::remove_file(&out);
    let src = format!(
        "f() {{ echo fn:$1 > {out}; }}\n\
         f hello\n\
         printf 'pipe\\n' | read v\n\
         echo $v >> {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "fn:hello\npipe\n");
}

#[test]
fn heredoc_keeps_every_line() {
    let out = path("heredoc");
    let _ = fs::remove_file(&out);
    let src = format!("cat <<EOF > {out}\nalpha\nbeta\nEOF\n");
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "alpha\nbeta\n");
}

#[test]
fn profiler_counts_work() {
    let (status, shell) = run("x=1; echo $x; echo ${x}");
    assert_eq!(status, 0);
    assert!(shell.profile.commands >= 2);
    assert!(shell.profile.expansions >= 2);
    assert!(shell.profile.exec_ns > 0);
    assert!(shell.profile.report().contains("commands:"));
}

#[test]
fn errexit_stops_script() {
    let out = path("errexit");
    let _ = fs::remove_file(&out);
    let (status, _) = run(&format!("set -e; false; echo nope > {out}"));
    assert_eq!(status, 1);
    assert!(!std::path::Path::new(&out).exists());
}

#[test]
fn and_or_short_circuit_and_negation() {
    let out = path("and-or");
    let _ = fs::remove_file(&out);
    let src = format!(
        "false && echo bad > {out} || echo ok > {out}; \
         ! false && echo not >> {out}; \
         true || echo bad2 >> {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "ok\nnot\n");
}

#[test]
fn errexit_ignores_short_circuited_and_or() {
    let out = path("errexit-and-or");
    let _ = fs::remove_file(&out);
    let (status, _) = run(&format!("set -e; false && echo bad > {out}; echo ok > {out}"));
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "ok\n");
}

#[test]
fn grouped_command_runs_in_subshell() {
    let out = path("group");
    let _ = fs::remove_file(&out);
    let src = format!(
        "x=outer; ( x=inner; echo sub:$x > {out} ); echo main:$x >> {out}"
    );
    let (status, shell) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "sub:inner\nmain:outer\n");
    assert_eq!(shell.var("x").as_deref(), Some("outer"));
}

#[test]
fn stderr_can_be_duplicated_to_stdout() {
    let out = path("dup-fd");
    let _ = fs::remove_file(&out);
    let src = format!("sh -c 'echo e >&2' > {out} 2>&1");
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "e\n");
}

#[test]
fn array_literals_and_expansion() {
    let out = path("array");
    let _ = fs::remove_file(&out);
    let src = format!(
        "a=(my\\ notes.txt 'a b.md'); \
         printf '<%s>\\n' \"${{a[@]}}\" > {out}; \
         echo count=${{#a}} >> {out}; \
         echo second=${{a[2]}} >> {out}; \
         printf '[%s]\\n' ${{a[1..2]}} >> {out}; \
         echo joined=\"${{a[*]}}\" >> {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "<my notes.txt>\n<a b.md>\ncount=2\nsecond=a b.md\n[my notes.txt]\n[a b.md]\njoined=my notes.txt a b.md\n"
    );
}

#[test]
fn array_methods_and_scalar_context_error() {
    let out = path("array-methods");
    let _ = fs::remove_file(&out);
    let src = format!(
        "a=(x y); a.push(z); a.set(2 Q); a.insert(1 F); a.remove(3); \
         printf '%s\\n' \"${{a[*]}}\" > {out}; \
         a.pop(); echo pop=${{#a}} >> {out}; \
         export a 2>/dev/null; echo export=$? >> {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "F x z\npop=2\nexport=1\n");
}

#[test]
fn associative_arrays_and_methods() {
    let out = path("assoc");
    let _ = fs::remove_file(&out);
    let src = format!(
        "m=([name]=mikan [lang]=rust); : > {out}; \
         for k in ${{m.keys}}; do echo \"$k=${{m[$k]}}\" >> {out}; done; \
         printf 'n=%s\\n' \"${{m[name]}}\" >> {out}; \
         m.set(lang zig); echo lang=${{m[lang]}} >> {out}; \
         if m.has(name); then echo has >> {out}; fi; \
         m.remove(name); echo count=${{#m}} >> {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    let text = fs::read_to_string(&out).unwrap();
    assert!(text.contains("name=mikan\n"));
    assert!(text.contains("lang=rust\n"));
    assert!(text.contains("n=mikan\n"));
    assert!(text.contains("lang=zig\n"));
    assert!(text.contains("has\n"));
    assert!(text.contains("count=1\n"));
}

#[test]
fn collect_reads_nul_delimited_stdin() {
    let out = path("collect");
    let _ = fs::remove_file(&out);
    let src = format!(
        "printf 'a\\0b\\0' | collect x; printf '<%s>\\n' \"${{x[@]}}\" > {out}; \
         printf '' | collect y; echo empty=${{#y}} >> {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "<a>\n<b>\nempty=0\n");
}

#[test]
fn multiword_at_sign_preserves_spaces() {
    let out = path("dollar-at");
    let _ = fs::remove_file(&out);
    let src = format!(
        "set -- 'a b' c; printf '<%s>\\n' \"$@\" > {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "<a b>\n<c>\n");
}

#[test]
fn catch_receives_error_info_and_always_runs() {
    let out = path("catch");
    let _ = fs::remove_file(&out);
    let src = format!(
        "{{ echo nope > {out}; false; echo later >> {out}; }} \
         catch e {{ printf 'cmd=%s status=%s line=%s\\n' \"${{e[cmd]}}\" \"${{e[status]}}\" \"${{e[line]}}\" > {out}; }} \
         always {{ echo cleanup >> {out}; }}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    let text = fs::read_to_string(&out).unwrap();
    assert!(text.contains("cmd=false status=1 line="), "{}", text);
    assert!(text.contains("cleanup\n"), "{}", text);
    assert!(!text.contains("later"));
}

#[test]
fn lineno_and_catch_line_come_from_the_ast() {
    let out = path("lineno");
    let _ = fs::remove_file(&out);
    let src = format!(
        "echo false > /dev/null\nf() {{\n  echo $LINENO >> {out}\n}}\nf\n{{ echo $LINENO >> {out}\n  false\n}} catch e {{ echo ${{e[line]}} >> {out}; }}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "3\n6\n7\n");
}

#[test]
fn always_runs_on_success_but_not_on_exit() {
    let out = path("always");
    let _ = fs::remove_file(&out);
    let src = format!(
        "{{ true; }} always {{ echo first > {out}; }}; \
         {{ exit 7; }} always {{ echo skipped > {out}; }}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 7);
    assert_eq!(fs::read_to_string(&out).unwrap(), "first\n");
}

#[test]
fn catch_block_forces_nounset_and_pipefail() {
    let out = path("catch-strict");
    let _ = fs::remove_file(&out);
    let src = format!(
        "{{ echo $undefined; }} catch e {{ echo nounset >> {out}; }}; \
         {{ false | true; }} catch e {{ echo pipefail >> {out}; }}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "nounset\npipefail\n");
}

#[test]
fn condition_failures_do_not_enter_catch() {
    let out = path("catch-cond");
    let _ = fs::remove_file(&out);
    let src = format!(
        "{{ if false; then echo bad; fi; false && echo no; ! true; \
           echo ok > {out}; }} catch e {{ echo caught >> {out}; }}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "ok\n");
}

#[test]
fn nested_catch_and_always_on_return() {
    let out = path("catch-nested");
    let _ = fs::remove_file(&out);
    let src = format!(
        "f() {{ {{ {{ false; }} catch e {{ echo inner > {out}; }}; return 5; }} \
         always {{ echo cleanup >> {out}; }}; }}; \
         f; echo f=$? >> {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "inner\ncleanup\nf=5\n");
}

#[test]
fn glob_modifiers_filter_sort_and_take() {
    let prefix = format!("/tmp/zrsh-test-{}-glob", std::process::id());
    let a = format!("{}-a.rs", prefix);
    let b = format!("{}-b.rs", prefix);
    let hidden = format!("{}-.hidden.rs", prefix);
    let txt = format!("{}-c.txt", prefix);
    fs::write(&a, "short\n").unwrap();
    fs::write(&b, "x".repeat(2000)).unwrap();
    fs::write(&hidden, "hidden\n").unwrap();
    fs::write(&txt, "text\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&b, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let pattern = format!("{}*.rs(", prefix);
    let out = path("glob-mod");
    let _ = fs::remove_file(&out);

    let src = format!(
        "printf '[%s]\\n' {pattern}file; sort -size; take 1) > {out}; \
         printf '[%s]\\n' {pattern}file & exec) >> {out}; \
         printf '[%s]\\n' {pattern}file & size > 1KiB) >> {out}; \
         printf '[%s]\\n' {pattern}file; dotfiles) >> {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    let text = fs::read_to_string(&out).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], format!("[{}]", b));
    assert_eq!(lines[1], format!("[{}]", b));
    assert_eq!(lines[2], format!("[{}]", b));
    assert!(lines[3..].iter().any(|l| *l == format!("[{}]", a)));
    assert!(lines[3..].iter().any(|l| *l == format!("[{}]", b)));
    assert!(lines[3..].iter().any(|l| *l == format!("[{}]", hidden)));
    assert!(!text.contains("c.txt"));

    let no_match = format!("printf '[%s]\\n' {prefix}zzz*.rs(file)");
    let (status, _) = run(&no_match);
    assert_eq!(status, 1);

    let out2 = path("glob-nomatch");
    let _ = fs::remove_file(&out2);
    let empty = format!("printf '[%s]\\n' {prefix}zzz*.rs(file; nomatch: empty) > {out2}");
    let (status, _) = run(&empty);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out2).unwrap(), "[]\n");

    for f in [&a, &b, &hidden, &txt] {
        let _ = fs::remove_file(f);
    }
}

#[test]
fn local_array_is_scoped_to_function() {
    let out = path("local-array");
    let _ = fs::remove_file(&out);
    let src = format!(
        "x=global; a=(global); \
         f() {{ local x=local a=(local); printf '%s:%s\\n' \"$x\" \"${{a[1]}}\" > {out}; }}; \
         f; printf '%s:%s\\n' \"$x\" \"${{a[1]}}\" >> {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "local:local\nglobal:global\n");
}

#[test]
fn exit_trap_runs_and_preserves_exit_status() {
    let out = path("trap-exit");
    let _ = fs::remove_file(&out);
    let src = format!(
        "trap 'echo bye >> {out}' EXIT; echo start > {out}; exit 4"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 4);
    assert_eq!(fs::read_to_string(&out).unwrap(), "start\nbye\n");
}

#[test]
fn trap_lists_ignores_and_resets() {
    let out = path("trap-list");
    let _ = fs::remove_file(&out);
    let src = format!(
        "trap 'echo a' INT; trap '' TERM; trap > {out}; \
         trap - INT TERM; trap >> {out}"
    );
    // A child process: an ignored TERM here would be inherited by the
    // shells other tests start meanwhile.
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh")).args(["-c", &src]).status().unwrap();
    assert_eq!(status.code(), Some(0));
    let text = fs::read_to_string(&out).unwrap();
    assert!(text.contains("trap -- 'echo a' INT\n"), "{}", text);
    assert!(text.contains("trap -- '' TERM\n"), "{}", text);
    assert_eq!(text.lines().filter(|l| l.starts_with("trap --")).count(), 2);
}

#[test]
fn command_query_and_function_bypass() {
    let out = path("command");
    let _ = fs::remove_file(&out);
    let src = format!(
        "echo() {{ printf 'fake\\n'; }}; \
         command echo real > {out}; echo >> {out}; \
         command -v printf >> {out}; \
         command -v nosuch >> {out}; printf 's=%s\\n' \"$?\" >> {out}; \
         f() {{ :; }}; command -v f >> {out}; \
         command -V f >> {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "real\nfake\nprintf\ns=1\nf\nf is a function\n"
    );
}

#[test]
fn umask_query_set_and_restore() {
    let out = path("umask");
    let _ = fs::remove_file(&out);
    let src = format!("umask > {out}; umask 0077 >> {out}; umask >> {out}; umask 0022 >> {out}; umask >> {out}");
    // A child process: the umask is process-wide, and subshells in tests
    // running on other threads save and restore it.
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh")).args(["-c", &src]).status().unwrap();
    assert!(status.success());
    let lines: Vec<String> = fs::read_to_string(&out).unwrap().lines().map(String::from).collect();
    // Setting the mask prints nothing; only the bare queries produce output.
    assert_eq!(lines[1..], ["0077", "0022"]);
}

#[test]
fn times_and_wait_builtins() {
    let out = path("times-wait");
    let _ = fs::remove_file(&out);
    let src = format!(
        "times > {out}; wait >> {out}; echo w=$? >> {out}; \
         wait 999999 2>/dev/null >> {out}; echo x=$? >> {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    let text = fs::read_to_string(&out).unwrap();
    let mut lines = text.lines();
    for _ in 0..2 {
        let line = lines.next().expect("times reports two lines");
        assert_eq!(line.split_whitespace().count(), 2, "{}", line);
        // POSIX: "%dm%fs %dm%fs", like `0m0.012000s`.
        assert!(line.split_whitespace().all(|f| f.strip_suffix('s').and_then(|f| f.split_once('m')).is_some_and(|(m, s)| m.parse::<u64>().is_ok() && s.parse::<f64>().is_ok())), "{}", line);
    }
    assert_eq!(lines.next(), Some("w=0"));
    assert_eq!(lines.next(), Some("x=127"));
}

#[test]
fn ulimit_query_and_set() {
    let out = path("ulimit");
    let _ = fs::remove_file(&out);
    let src = format!(
        "old=$(ulimit -n); ulimit -n > {out}; ulimit -a >> {out}; \
         ulimit -S -n 256; ulimit -n >> {out}; ulimit -S -n $old; ulimit -n >> {out}"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    let text = fs::read_to_string(&out).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].parse::<u64>().is_ok(), "{}", lines[0]);
    assert_eq!(lines.len(), 13);
    assert!(text.contains("open files: "));
    assert_eq!(lines[11], "256");
    assert_eq!(lines[12], lines[0]);
}

#[test]
fn digits_before_redirect_are_fd_only_when_adjacent() {
    let out = path("ionum");
    let err = path("ionum-err");
    let _ = fs::remove_file(&out);
    let src = format!("echo 5 > {out}; echo 7 1>>{out}; 2>{err} ls /nonexistent-zrsh");
    run(&src);
    assert_eq!(fs::read_to_string(&out).unwrap(), "5\n7\n");
    assert!(!fs::read_to_string(&err).unwrap().is_empty());
    assert!(zrsh::parser::parse("echo x 300>/dev/null").is_err());
}

#[test]
fn here_docs_expand_and_end_at_delimiter() {
    let out = path("heredoc-expand");
    let _ = fs::remove_file(&out);
    let src = format!(
        "v=1\ncat <<EOF >{out}\n$v \"q\" \\\"x\\\" \\$v $(echo s)\nEOF\ncat <<'EOF' >>{out}\n$v\nEOF\ncat <<-E >>{out}\n\tt\n\tE\nwhile read l; do echo \"[$l]\"; done <<EOF >>{out}\na\nb\nEOF\necho after >>{out}\n"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "1 \"q\" \\\"x\\\" $v s\n$v\nt\n[a]\n[b]\nafter\n"
    );
}

#[test]
fn redirect_targets_expand_and_compound_commands_redirect() {
    let out = path("redir-expand");
    let _ = fs::remove_file(&out);
    let src = format!(
        "f={out}\nif true; then echo in; fi > \"$f\"\nfor i in 1 2; do echo $i; done >> $f\n>>$f echo lead\n{{ echo b; }} >> $f\nwhile read l; do echo \"<$l>\"; done < $f >> $f.2\ncat $f.2 >> $f"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "in\n1\n2\nlead\nb\n<in>\n<1>\n<2>\n<lead>\n<b>\n"
    );
    let _ = fs::remove_file(format!("{out}.2"));
}

#[test]
fn pipeline_stages_can_be_compound_and_run_as_subshells() {
    let out = path("pipe-compound");
    let _ = fs::remove_file(&out);
    let src = format!(
        "f() {{ i=0; while [ $i -lt 20000 ]; do echo l; i=$((i+1)); done; }}\n\
         f | wc -l | tr -d ' ' > {out}\n\
         printf 'a\\nb\\n' | while read x; do echo \"<$x>\"; done >> {out}\n\
         {{ echo g; }} | cat >> {out}\n\
         while :; do echo y; done | head -n 1 >> {out}\n\
         x=1 | cat; cd / | cat; echo \"x=[$x]\" >> {out}\n\
         echo hi | read v; echo \"v=$v\" >> {out}\n\
         ! true | false; echo \"neg=$?\" >> {out}\n"
    );
    let cwd = std::env::current_dir().unwrap();
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(std::env::current_dir().unwrap(), cwd);
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "20000\n<a>\n<b>\ng\ny\nx=[]\nv=hi\nneg=0\n"
    );
}

#[test]
fn high_fds_dot_and_exec_redirects() {
    let dir = path("fds");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(format!("{dir}/lib.sh"), "echo sourced $x\nlib_f() { echo libf; }\nreturn 3\necho no\n").unwrap();
    // Runs in a child zrsh process because `exec` changes process-wide fds.
    let script = format!(
        "cd {dir}\n\
         echo x 5>f5 > out\n\
         {{ echo to3 >&3; }} 3>f3\n\
         sh -c 'echo ext3 >&3' 3>>f3\n\
         x=1; . ./lib.sh >> out; echo \"ret=$?\" >> out; lib_f >> out\n\
         exec 4>f4; echo via4 >&4; sh -c 'echo ext4 >&4'; exec 4>&-\n\
         echo closed >&4 2>/dev/null || echo close-failed >> out\n\
         exec 3<f3; read l <&3; echo \"read3=$l\" >> out\n\
         exec echo replaced >> out\n\
         echo not-reached >> out\n"
    );
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh"))
        .args(["-c", &script])
        .status()
        .unwrap();
    assert!(status.success());
    let read = |f: &str| fs::read_to_string(format!("{dir}/{f}")).unwrap();
    assert_eq!(read("f5"), "");
    assert_eq!(read("f3"), "to3\next3\n");
    assert_eq!(read("f4"), "via4\next4\n");
    assert_eq!(read("out"), "x\nsourced 1\nret=3\nlibf\nclose-failed\nread3=to3\nreplaced\n");
}

#[test]
fn command_substitution_inherits_stdin_stderr_and_read_is_unbuffered() {
    let dir = path("subst-io");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let script = format!(
        "cd {dir}\n\
         x=$(echo cap; echo err1 >&2) 2>/dev/null\n\
         f() {{ y=$(echo err2 >&2); }}\n\
         f 2>/dev/null\n\
         echo piped | {{ v=$(cat); echo \"x=$x v=$v\" > out; }}\n\
         read a; echo \"a=$a\" >> out; cat >> out\n"
    );
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh"))
        .args(["-c", &script])
        .stdin(fs::File::open({
            fs::write(format!("{dir}/in"), "l1\nl2\nl3\n").unwrap();
            format!("{dir}/in")
        }).unwrap())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    assert_eq!(
        fs::read_to_string(format!("{dir}/out")).unwrap(),
        "x=cap v=piped\na=l1\nl2\nl3\n"
    );
}

#[test]
fn posix_parameter_operators_and_unsplit_assignments() {
    let out = path("param-ops");
    let _ = fs::remove_file(&out);
    let src = format!(
        "unset u; e=; v=file.tar.gz; y='a  b'; x=$y\n\
         echo \"${{u:-def}} ${{u-d2}} ${{e:-ne}} ${{e-kept}}|${{u:+a}}|${{v:+set}}\" > {out}\n\
         echo \"${{v%.gz}} ${{v%%.*}} ${{v#*.}} ${{v##*.}}\" >> {out}\n\
         : ${{w:=assigned}}; echo \"$w [$x]\" >> {out}\n"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "def d2 ne ||set\nfile.tar file tar.gz gz\nassigned [a  b]\n"
    );
    let (status, _) = run("echo ${u:?missing}; touch /should-not-run");
    assert_eq!(status, 1);
    let (status, _) = run("set -u; : $nope; exit 0");
    assert_eq!(status, 1);
}

#[test]
fn case_order_alternation_fallthrough_until_and_reserved_words() {
    let out = path("case-until");
    let _ = fs::remove_file(&out);
    let src = format!(
        "p='a*'\n\
         case x in *) echo star;; x) echo x;; esac > {out}\n\
         case b in a|b) echo alt;& c) echo fell;; d) echo no;; esac >> {out}\n\
         case abc in $p) echo patexp;; esac >> {out}\n\
         case ab in \"a*\") echo bad;; (a*) echo glob;; esac >> {out}\n\
         i=0; until [ $i -ge 2 ]; do echo u$i; i=$((i+1)); done >> {out}\n\
         [ a != b ] && echo a}}b {{}} \\* ~ >> {out}\n"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    let home = std::env::var("HOME").unwrap();
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        format!("star\nalt\nfell\npatexp\nglob\nu0\nu1\na}}b {{}} * {home}\n")
    );
}

#[test]
fn scoping_readonly_unset_test_printf_getopts() {
    let out = path("builtins-posix");
    let _ = fs::remove_file(&out);
    let src = format!(
        "f() {{ x=1; }}; f\n\
         g() {{ local y=1; h; echo \"x=$x y-in-g=$y\" > {out}; }}; h() {{ y=2; }}; g; echo \"y=[$y]\" >> {out}\n\
         test -d / -a ! -e /nonexistent && [ \\( 1 -lt 2 \\) -o x = y ] && echo test-ok >> {out}\n\
         printf '%5s|%-3s|%03d|%x|%.2f|%b\\n' ab c 7 255 3.14159 'a\\101' >> {out}\n\
         while getopts ab: o -a -b v; do echo \"$o${{OPTARG-}}\" >> {out}; done\n\
         FOO=bar; sh -c 'echo \"child=[$FOO]\"' >> {out}; export FOO; sh -c 'echo \"child=[$FOO]\"' >> {out}\n\
         readonly r=1; (unset r 2>/dev/null); echo \"r=$r\" >> {out}\n"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "x=1 y-in-g=2\ny=[]\ntest-ok\n   ab|c  |007|ff|3.14|aA\na\nbv\nchild=[]\nchild=[bar]\nr=1\n"
    );
    // Special builtin errors end a script (POSIX 2.8.1).
    let (status, _) = run("readonly q=1; unset q; exit 0");
    assert_eq!(status, 1);
    let (status, _) = run("unset 'a[0]'; exit 0");
    assert_eq!(status, 2);
    let (status, _) = run("readonly q=1; q=2; exit 0");
    assert_eq!(status, 1);
}

#[test]
fn read_splits_by_ifs_and_fields_keep_empty_nonwhitespace_splits() {
    let out = path("read-ifs");
    let _ = fs::remove_file(&out);
    let src = format!(
        "IFS=: read a b <<X\np:q:r\nX\necho \"[$a][$b]\" > {out}\n\
         read a b c <<X\nsolo\nX\necho \"st=$? [$a][$b][$c]\" >> {out}\n\
         read -r x <<'X'\nraw\\ value\nX\necho \"[$x]\" >> {out}\n\
         printf 'l1 a\\nl2\\n' | while read k v; do echo \"k=$k v=$v\" >> {out}; done\n\
         v='a::b:'; IFS=:; set -- $v; echo \"$# [$1][$2][$3]\" >> {out}\n\
         zz=1 true; echo \"zz=[$zz]\" >> {out}\n"
    );
    let (status, _) = run(&src);
    assert_eq!(status, 0);
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "[p][q:r]\nst=0 [solo][][]\n[raw\\ value]\nk=l1 v=a\nk=l2 v=\n3 [a][][b]\nzz=[]\n"
    );
}

#[test]
fn subshells_isolate_state_and_posix_syntax_details() {
    let dir = path("subshell-syntax");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    // A child process: these change cwd and umask, which are per-process.
    let script = format!(
        "cd {dir}\n\
         x=1; y=$(x=2; cd /; echo in); echo \"x=$x y=$y $(pwd | grep -c subshell)\" > out\n\
         z=$(exit 3); echo \"st=$?\" >> out\n\
         (trap 'echo sub-exit >> out' EXIT; :)\n\
         for i in 1 2; do for j in a b; do [ $j = b ] && break 2; echo $i$j >> out; done; done\n\
         echo \"$(echo \"in \\\"q\\\"\")\" $'t\\x41b' >> out\n\
         echo con\\\n\
         tinued >> out\n\
         set -C; echo a > f; echo b > f 2>/dev/null || echo clobber-blocked >> out; echo c >| f; cat f >> out\n\
         set -o | grep -c 'noclobber *on' >> out; set a b; echo \"$# $-\" >> out\n"
    );
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh")).args(["-c", &script]).status().unwrap();
    assert!(status.success());
    assert_eq!(
        fs::read_to_string(format!("{dir}/out")).unwrap(),
        "x=1 y=in 1\nst=3\nsub-exit\n1a\nin \"q\" tAb\ncontinued\nclobber-blocked\nc\n1\n2 C\n"
    );
}

#[test]
fn background_jobs_and_wait() {
    let out = path("bg");
    let _ = fs::remove_file(&out);
    let src = format!(
        "(exit 3) & p=$!; wait $p; echo \"st=$?\" > {out}\n\
         f() {{ echo bg-fn >> {out}; }}; f & wait\n\
         sh -c 'exit 5' & wait $!; echo \"ext=$?\" >> {out}\n\
         wait 99999 2>/dev/null; echo \"unknown=$?\" >> {out}\n"
    );
    let started = std::time::Instant::now();
    let (status, _) = run(&format!("sleep 0.3 & sleep 0.3 & wait\n{src}"));
    assert!(started.elapsed() < std::time::Duration::from_millis(550), "jobs ran one after another");
    assert_eq!(status, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "st=3\nbg-fn\next=5\nunknown=127\n");
}

#[test]
fn signal_traps_run_between_commands() {
    // A child process: signal dispositions are process-wide.
    let script = "trap 'echo caught' TERM; kill -TERM $$; echo after\n\
                  trap '' USR1; kill -USR1 $$; echo ignored\n\
                  trap 'echo bye; exit 7' INT; kill -INT $$; echo not-reached\n";
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh")).args(["-c", script]).output().unwrap();
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "caught\nafter\nignored\nbye\n");
}

#[test]
fn strict_blocks_catch_failed_substitutions_and_ignore_sigpipe_stages() {
    let out = path("strict-subst");
    let _ = fs::remove_file(&out);
    let src = format!(
        "f() {{ {{ local x=$(false); echo ran >> {out}; }} catch e {{ echo \"local ${{e[cmd]}} ${{e[status]}}\" >> {out}; }}; }}; f\n\
         {{ echo \"$(exit 4)\" >> {out}; }} catch e {{ echo \"echo ${{e[status]}}\" >> {out}; }}\n\
         {{ yes | head -n 1 > /dev/null; echo pipe-ok >> {out}; }} catch e {{ echo pipe-caught >> {out}; }}\n\
         {{ true | false | true; }} catch e {{ echo \"pipefail ${{e[status]}}\" >> {out}; }}\n\
         echo \"outside [$(false)]\" >> {out}\n"
    );
    // A child process: the test harness leaves SIGPIPE ignored, so `yes`
    // would exit 1 on EPIPE here instead of dying with 141 as under zrsh.
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh")).args(["-c", &src]).status().unwrap();
    assert!(status.success());
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "local false 1\necho 4\npipe-ok\npipefail 1\noutside []\n"
    );
}

#[test]
fn local_attributes_end_with_the_function() {
    let out = path("local-attrs");
    let _ = fs::remove_file(&out);
    let src = format!(
        "V=global\n\
         f() {{ local V=local; export V; readonly V; local U; echo \"${{U-unset}}\" >> {out}; }}; f\n\
         export -p | grep -c ' V=' >> {out}\n\
         V=new; echo $V >> {out}\n\
         x=\"a'b\"; export x; export -p | grep ' x=' >> {out}\n\
         export -n x; export -p | grep -c ' x=' >> {out}\n"
    );
    run(&src);
    assert_eq!(fs::read_to_string(&out).unwrap(), "unset\n0\nnew\nexport x='a'\"'\"'b'\n0\n");
}

#[test]
fn job_table_ids_and_jobs_output() {
    // A child zrsh with stdin not a terminal: the non-tty job-control paths.
    let script = "fg; echo fg=$?\n\
                  sleep 0.2 & sleep 0.2 | cat & (exit 3) &\n\
                  sleep 0.1; jobs\n\
                  jobs; jobs -p %sleep 2>&1 | grep -c ambiguous\n\
                  kill %?cat; wait %2; echo cat=$?\n\
                  wait %1; echo one=$?; wait %%; echo none=$?\n\
                  set -m; echo \"flags=$-\"\n\
                  sleep 5 & kill -STOP %+; sleep 0.1; jobs\n\
                  bg; jobs -l | grep -c Running; kill %1; wait %1; echo term=$?\n\
                  sh -c 'exit 4' & fg; echo fg=$?\n";
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh"))
        .args(["-c", script])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "fg=2\n\
         [1]   Running                    sleep 0.2\n\
         [2] - Running                    sleep 0.2 | cat\n\
         [3] + Done(3)                    (exit 3)\n\
         [1] - Running                    sleep 0.2\n\
         [2] + Running                    sleep 0.2 | cat\n\
         1\n\
         cat=143\n\
         one=0\n\
         none=127\n\
         flags=m\n\
         [1] + Stopped                    sleep 5\n\
         [1] sleep 5\n\
         1\n\
         term=143\n\
         sh -c 'exit 4'\n\
         fg=4\n"
    );
}

#[test]
fn if_without_taken_branch_exits_zero() {
    let (status, _) = run("if false; then :; fi");
    assert_eq!(status, 0);
}

#[test]
fn plain_brace_group_is_posix() {
    let (status, _) = run("{ false; x=after; }; [ \"$x\" = after ]");
    assert_eq!(status, 0);
}

/// `set -x`: PS4 is expanded (a substitution in it is not traced), and
/// assignments are traced with the words, quoted where needed.
#[test]
fn xtrace_expands_ps4_and_traces_assignments() {
    let src = "x=5; PS4='[$x $(echo cs)] '; set -x; echo 'a b' \"\" plain >/dev/null; y='1 2' z=3; a=1 true";
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh")).args(["-c", src]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stderr), "[5 cs] echo 'a b' '' plain\n[5 cs] y='1 2' z=3\n[5 cs] a=1 true\n");
}

/// A process started in an in-process subshell is reaped by the shell
/// once it ends, not left a zombie (Linux /proc).
#[test]
fn subshell_background_processes_are_reaped() {
    let src = "(sleep 0.1 &); x=$(sleep 0.1 & echo s); sleep 0.4; cat /proc/[0-9]*/stat 2>/dev/null | awk -v p=$$ '$4 == p && $3 == \"Z\"' | wc -l";
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh")).args(["-c", src]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "0");
}

/// POSIX: `break n` / `continue n` past the outermost loop act on it.
#[test]
fn loop_counts_past_the_outermost_loop() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh"))
        .args(["-c", "for i in a; do break 2; done; echo b; for i in 1 2; do for j in a; do continue 5; done; echo no; done; echo c"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "b\nc\n");
}

#[test]
fn posix_quoting_ifs_aliases_arith_and_scoping_edge_cases() {
    let script = r#"
alias FOR1='for '
alias FOR2='FOR1 '
alias eye1='i '
alias eye2='eye1 '
alias IN='in '
alias onetwo='$one "2" '
one=1
FOR2 eye2 IN onetwo 3; do printf '%s,' "$i"; done
echo
printf '%d,%d,%s,%s,%s\n' \
    "$(printf '%s' $'\c'' | wc -c)" \
    "$(printf '%s' $'\c\\' | wc -c)" \
    $'\uZ' $'\x' $'\z'
cr=$'a\rb'
set -- $cr
echo "ifs_cr=$#"
echo "sc=$(( 0 && (1 / 0) )),$(( 1 || (1 / 0) )),$(( 1 ? 7 : (1 / 0) ))"
f() {
    local x=loc
    unset x
    echo "temp=${x-unset}"
    E=env local v=var
    echo "decl=$E:$v"
}
x=glob
x=tmp f
IFS=''
arr=(a 'b c')
printf '<%s>' ${arr[*]}
echo
"#;
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh"))
        .args(["-c", script])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "1,2,3,\n1,1,\\uZ,\\x,\\z\nifs_cr=1\nsc=0,1,7\ntemp=tmp\ndecl=env:var\n<a><b c>\n"
    );
}

#[test]
fn posix_builtins_umask_test_getopts_trap_kill_and_overflow() {
    let script = r#"
(umask 0124; umask a=,a=u; umask)
[ \( ! -z foo \) -a -O . ] && echo test_ok
set -- -a -b
OPTIND=1
getopts "ab" opt; getopts "ab" opt; getopts "ab" opt
echo "opt=$opt:$OPTIND:${OPTARG-unset}"
(return 2147483648) 2>/dev/null; echo "ovf=$?"
kill -L USR1
(trap 'echo <' EXIT) 2>/dev/null; echo "trap_err=$?"
"#;
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh"))
        .args(["-c", script])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "0111\ntest_ok\nopt=?:3:\novf=1\n10\ntrap_err=0\n"
    );
}

#[test]
fn glob_modifiers_extended_vocabulary_and_subdirs() {
    let dir = format!("/tmp/zrsh-test-{}-globext", std::process::id());
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(format!("{}/s1", dir)).unwrap();
    fs::create_dir_all(format!("{}/s2", dir)).unwrap();
    fs::write(format!("{}/s1/a.rs", dir), "1234").unwrap();
    fs::write(format!("{}/s2/b.rs", dir), "12345678").unwrap();
    std::os::unix::fs::symlink("s1/a.rs", format!("{}/good_link", dir)).unwrap();
    std::os::unix::fs::symlink("missing_target.so", format!("{}/dead_link", dir)).unwrap();

    let uid = std::os::unix::fs::MetadataExt::uid(&fs::metadata(&dir).unwrap());
    let gid = std::os::unix::fs::MetadataExt::gid(&fs::metadata(&dir).unwrap());
    let script = format!(
        r#"
cd {dir}
printf '%s,' */*.rs(file & size >= 4B & size <= 8B & size != 5B)
echo
printf '%s\n' *(broken)
printf '%s\n' *(link & !broken & symlink_target: 's1/*.rs')
printf '%s\n' *(target: '*.so')
printf '%s,' */*.rs(owner: {uid} & group: {gid} & readable & writable)
echo
printf '<%s>\n' *.nope(nomatch: empty)
"#
    );
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh"))
        .args(["-c", &script])
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "s1/a.rs,s2/b.rs,\ndead_link\ngood_link\ndead_link\ns1/a.rs,s2/b.rs,\n<>\n"
    );
}

#[test]
fn printf_float_validation_and_cli_version() {
    let ver = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(ver.status.success());
    assert_eq!(String::from_utf8_lossy(&ver.stdout), format!("zrsh {}\n", env!("CARGO_PKG_VERSION")));

    let script = r#"
printf '%.1f|%s\n' "'A" "$?"
printf '%f|%F|%f\n' nan nan -inf
printf '%.1f|' 1.5xyz 2>/dev/null
echo "st=$?"
"#;
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh"))
        .args(["-c", script])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "65.0|0\nnan|NAN|-inf\n1.5|st=1\n");
}

#[test]
fn glob_modifier_recursive_preserves_posix_double_star_and_avoids_symlink_loops() {
    let dir = format!("/tmp/zrsh-test-{}-globrec", std::process::id());
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(format!("{}/a/b", dir)).unwrap();
    fs::create_dir_all(format!("{}/.hidden", dir)).unwrap();
    fs::write(format!("{}/top.rs", dir), "1").unwrap();
    fs::write(format!("{}/a/mid.rs", dir), "12").unwrap();
    fs::write(format!("{}/a/b/deep.rs", dir), "123").unwrap();
    fs::write(format!("{}/.hidden/sec.rs", dir), "1234").unwrap();
    // Directory symlink cycle must not cause infinite recursion.
    std::os::unix::fs::symlink("..", format!("{}/a/loop_up", dir)).unwrap();

    let script = format!(
        r#"
cd {dir}
printf '%s,' *.rs(recursive & file)
echo
printf '%s,' a/*.rs(recursive & file)
echo
printf '%s,' *.rs(file; recursive; dotfiles)
echo
# Plain `**` remains standard POSIX single-level wildcard!
printf '%s,' **.rs
echo
(printf '%s' *.rs(!recursive)) 2>/dev/null; echo "neg=$?"
"#
    );
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh"))
        .args(["-c", &script])
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "a/b/deep.rs,a/mid.rs,top.rs,\na/b/deep.rs,a/mid.rs,\n.hidden/sec.rs,a/b/deep.rs,a/mid.rs,top.rs,\ntop.rs,\nneg=1\n"
    );
}

#[test]
fn local_array_shadowing_collect_and_set_serialization() {
    let script = r#"
arr=(outer1 outer2)
scalar=outer_s
e=outer_e

f_shadow() {
    local arr=inner_scalar
    local scalar=(s1 's 2')
    local files
    printf 'one\0two three\0' | collect files
    echo "in_f:$arr|${scalar[2]}|${#files}:${files[2]}"
}
f_shadow
echo "after_f:${arr[1]},${arr[2]}|$scalar|${files-unset}"

{
    false
} catch e {
    echo "caught:${e[status]}"
}
echo "after_catch:$e"

__zrsh_arr=(1 '2 3')
__zrsh_map=([k]='v w')
set | grep '^__zrsh_'
"#;
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh"))
        .args(["-c", script])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "in_f:inner_scalar|s 2|2:two three\nafter_f:outer1,outer2|outer_s|unset\ncaught:1\nafter_catch:outer_e\n__zrsh_arr=('1' '2 3')\n__zrsh_map=(['k']='v w')\n"
    );
}

#[test]
fn extensible_core_complete_bindkey_and_examples_zrshrc() {
    let dir = format!("/tmp/zrsh-test-{}-zrshrc", std::process::id());
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(format!("{}/d1", dir)).unwrap();
    fs::create_dir_all(format!("{}/d2", dir)).unwrap();
    let rc_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/zrshrc");

    let script = format!(
        r#"
HOME="{dir}"
cd "{dir}"
. "{rc}"
pushd d1
pushd ../d2
pushd
popd
popd
complete
bindkey
complete -r git
complete -D _complete_cargo
complete
bindkey -r Alt-s
bindkey
"#,
        dir = dir,
        rc = rc_path.display()
    );
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_zrsh"))
        .args(["-c", &script])
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "~/d1 ~\n~/d2 ~/d1 ~\n~/d1 ~/d2 ~\n~/d2 ~\n~\ncomplete cargo _complete_cargo\ncomplete git _complete_git\ncomplete nix _complete_nix\nbindkey '^T' _fzf_insert_file\nbindkey '^[c' _fzf_cd_dir\nbindkey '^[s' _toggle_sudo\ncomplete -D _complete_cargo\ncomplete cargo _complete_cargo\ncomplete nix _complete_nix\nbindkey '^T' _fzf_insert_file\nbindkey '^[c' _fzf_cd_dir\n"
    );
}

#[test]
fn lazy_startup_environment_signals_and_subshell_pids() {
    let bin = env!("CARGO_BIN_EXE_zrsh");
    let cwd = std::env::current_dir().unwrap();
    let cwd_str = cwd.to_str().unwrap();

    // 1. `unset` + temp binding must not resurrect inherited environment value,
    //    and reassigning after `unset` must not re-export unless `export` runs.
    let script = format!(
        r#"
unset LAZY_VAR
LAZY_VAR=temp true
printf 'after_temp=%s\n' "${{LAZY_VAR-unset}}"
LAZY_VAR=local_only
"{bin}" -c 'printf "child1=%s\n" "${{LAZY_VAR-unset}}"'
export LAZY_VAR
"{bin}" -c 'printf "child2=%s\n" "${{LAZY_VAR-unset}}"'
export -n LAZY_VAR
printf 'shell_still=%s\n' "$LAZY_VAR"
"{bin}" -c 'printf "child3=%s\n" "${{LAZY_VAR-unset}}"'
"#,
        bin = bin
    );
    let out = std::process::Command::new(bin)
        .env("LAZY_VAR", "from_env")
        .args(["-c", &script])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "after_temp=unset\nchild1=unset\nchild2=local_only\nshell_still=local_only\nchild3=unset\n"
    );

    // 2. Lazy `$$` and `$PPID` computed inside a forked pipeline stage match top-level values.
    let pid_script = r#"
sub_pid=$({ printf '%s\n' "$$"; } | cat)
sub_ppid=$({ printf '%s\n' "$PPID"; } | cat)
[ "$sub_pid" = "$$" ] && [ "$sub_ppid" = "$PPID" ] && printf 'pids=ok\n'
"#;
    let out = std::process::Command::new(bin).args(["-c", pid_script]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "pids=ok\n");

    // 3. Invalid inherited `PWD` resolves to physical cwd both in `pwd -L` and child `environ`,
    //    and C99 `%g` exponent rounding (`%.2g` on `99.9` -> `1e+02`) works without libm.
    let pwd_script = format!(
        r#"
pwd -L
"{bin}" -c 'printf "%s\n" "$PWD"'
printf '%.2g\n' 99.9
"#,
        bin = bin
    );
    let out = std::process::Command::new(bin)
        .current_dir(&cwd)
        .env("PWD", "/nonexistent/zrsh/lazy-pwd-check")
        .args(["-c", &pwd_script])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{}\n{}\n1e+02\n", cwd_str, cwd_str)
    );

    // 4. Vectorized array/positional pattern trimming, unquoted `${a[*]:-empty}` with `IFS=`,
    //    and `test -o <option>` / `[ -o <option> ]`.
    let vec_script = r#"
a=('foo bar.rs' 'baz.rs' 'qux.rs')
printf '<%s>' "${a[@]%.rs}"; printf '\n'
set -- 'p_one' 'p_two'
printf '<%s>' "${@#p_}"; printf '\n'
IFS=
b=("" "")
printf 'count='; set -- ${b[*]:-empty}; printf '%d\n' "$#"
[ -o nounset ]; printf 'u0=%d,' "$?"
set -u
[ -o nounset ]; printf 'u1=%d,' "$?"
[ ! -o vi ]; printf 'notvi=%d\n' "$?"
"#;
    let out = std::process::Command::new(bin).args(["-c", vec_script]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "<foo bar><baz><qux>\n<one><two>\ncount=2\nu0=1,u1=0,notvi=0\n"
    );
}

#[test]
fn captured_fd_swaps_epoch_vars_and_interactive_cnf_handler() {
    let bin = env!("CARGO_BIN_EXE_zrsh");
    // 1. `$(ext_cmd 2>&1)` and `$(ext_cmd 3>&1 1>&2 2>&3 3>&-)` (TUI stdout/stderr fd swap).
    let fd_script = r#"
a=$(sh -c 'printf "out:"; printf "err" >&2' 2>&1)
b=$(sh -c 'printf "err_only" >&2' 2>&1 >/dev/null)
c=$(sh -c 'printf "tui_screen" >&1; printf "selected_cmd" >&2' 3>&1 1>&2 2>&3 3>&-) 2>/dev/null
printf '<%s><%s><%s>\n' "$a" "$b" "$c"
case "$EPOCHSECONDS:$EPOCHREALTIME" in
    [0-9]*:[0-9]*.??????) printf 'epoch=ok\n' ;;
    *) printf 'epoch=bad:%s:%s\n' "$EPOCHSECONDS" "$EPOCHREALTIME" ;;
esac
"#;
    let out = std::process::Command::new(bin).args(["-c", fd_script]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "<out:err><err_only><selected_cmd>\nepoch=ok\n"
    );

    // 2. `command_not_found_handler`: active in interactive mode (both bare 127 and directory `auto_cd`),
    //    ignored in non-interactive scripts.
    let tmp = std::env::temp_dir().join(format!("zrsh-cnf-{}", std::process::id()));
    let sub = tmp.join("subdir");
    std::fs::create_dir_all(&sub).unwrap();
    let cnf_script = format!(
        "cd '{}'\n\
         command_not_found_handler() {{\n\
           if [ \"$#\" -eq 1 ] && [ -d \"$1\" ]; then cd -- \"$1\"; return $?; fi\n\
           printf 'cnf:%s:%d\\n' \"$1\" \"$#\"\n\
           return 127\n\
         }}\n\
         subdir\n\
         pwd\n\
         .. \n\
         pwd\n\
         definitely_missing_cmd_xyz a b\n\
         printf 'st=%d\\n' \"$?\"\n",
        tmp.display()
    );
    let out_i = std::process::Command::new(bin)
        .env("ENV", "")
        .env("PS1", "")
        .args(["-i", "+m", "-c", &cnf_script])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out_i.stdout),
        format!("{}\n{}\ncnf:definitely_missing_cmd_xyz:3\nst=127\n", sub.display(), tmp.display())
    );
    // Non-interactive `-c` does NOT invoke `command_not_found_handler`.
    let out_ni = std::process::Command::new(bin)
        .args(["-c", "command_not_found_handler() { echo SHOULD_NOT_RUN; }; definitely_missing_cmd_xyz; printf 'st=%d\\n' \"$?\""])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out_ni.stdout), "st=127\n");
    let _ = std::fs::remove_dir_all(&tmp);
}








