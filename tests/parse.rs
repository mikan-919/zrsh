//! Skeletal parser tests for zrsh.

use zrsh::parser::parse;

fn stmt_names(src: &str) -> Vec<&'static str> {
    parse(src).unwrap().stmts.iter().map(|s| s.name()).collect()
}

#[test]
fn simple_command_parses() {
    let names = stmt_names("echo hi");
    assert_eq!(names, vec!["simple"]);
}

#[test]
fn pipeline_parses() {
    let names = stmt_names("echo a | grep a");
    assert_eq!(names, vec!["pipeline"]);
}

#[test]
fn if_parses() {
    let names = stmt_names("if true; then echo yes; else echo no; fi");
    assert_eq!(names, vec!["if"]);
}

#[test]
fn elif_parses() {
    let names = stmt_names("if true; then echo yes; elif false; then echo no2; else echo no; fi");
    assert_eq!(names, vec!["if"]);
}

#[test]
fn while_parses() {
    let names = stmt_names("while true; do echo hi; done");
    assert_eq!(names, vec!["while"]);
}

#[test]
fn for_parses() {
    let names = stmt_names("for x in a b c; do echo $x; done");
    assert_eq!(names, vec!["for"]);
}

#[test]
fn case_parses() {
    let names = stmt_names("case x in a*) echo aa; ;; b*) echo bb; esac");
    assert_eq!(names, vec!["case"]);
}

#[test]
fn case_fallthrough_parses() {
    let names = stmt_names("case x in a*) echo aa; ;& b*) echo bb; esac");
    assert_eq!(names, vec!["case"]);
}

#[test]
fn function_def_parses() {
    let names = stmt_names("greet() { echo hi; }");
    assert_eq!(names, vec!["function-def"]);
}

#[test]
fn braced_block_parses() {
    let names = stmt_names("{ echo inside; }");
    assert_eq!(names, vec!["braced"]);
}

#[test]
fn redirects_parse() {
    let names = stmt_names("cat >out 2>err\necho hi | grep hi\ncat >>log");
    assert_eq!(names, vec!["simple", "pipeline", "simple"]);
}

#[test]
fn heredoc_parses() {
    let names = stmt_names("cat <<EOF\nline1\nEOF");
    assert_eq!(names, vec!["simple"]);
}

#[test]
fn comments_skipped() {
    let names = stmt_names("# a comment\necho hi\n# outro");
    assert_eq!(names, vec!["simple"]);
}

#[test]
fn negation_rejected() {
    let err = parse("! echo hi").unwrap_err();
    assert!(err.message.contains("!"));
}

#[test]
fn grouped_command_rejected() {
    let err = parse("( echo hi )").unwrap_err();
    assert!(err.message.contains("grouped") || err.message.contains("("));
}

#[test]
fn multi_statement_script() {
    let src = "echo hello\nif true; then echo yes; else echo no; fi\nfor x in a b; do echo $x; done\ncase x in a*) echo aa; ;; *) echo other; esac\ngreet() { echo hi; }\ngreet\n{ echo b; }";
    let names = stmt_names(src);
    assert_eq!(
        names,
        vec!["simple", "if", "for", "case", "function-def", "simple", "braced"]
    );
}
