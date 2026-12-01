//! Runs zrsh on tests/posix/cases/*.sh and compares stdout plus the exit
//! status with the matching .expected file (see tests/posix/compare.sh).

use std::fs;
use std::process::Command;

#[test]
fn posix_cases_match_expected_output() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/posix/cases");
    let mut failures = Vec::new();
    let mut cases: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "sh"))
        .collect();
    cases.sort();
    assert!(!cases.is_empty());
    for case in cases {
        let expected = fs::read_to_string(case.with_extension("expected"))
            .unwrap_or_else(|_| panic!("{} has no .expected file", case.display()));
        let out = Command::new(env!("CARGO_BIN_EXE_zrsh")).arg(&case).output().unwrap();
        let actual = format!("{}status={}\n", String::from_utf8_lossy(&out.stdout), out.status.code().unwrap_or(-1));
        if actual != expected {
            failures.push(format!("{}:\n--- expected\n{}--- actual\n{}", case.display(), expected, actual));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
