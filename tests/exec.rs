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
