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
