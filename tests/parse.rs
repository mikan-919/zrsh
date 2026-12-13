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
fn negation_parses() {
    assert_eq!(stmt_names("! echo hi"), vec!["not"]);
}

#[test]
fn grouped_command_parses() {
    assert_eq!(stmt_names("( echo hi; echo bye )"), vec!["group"]);
}

#[test]
fn and_or_lists_parse() {
    assert_eq!(stmt_names("false && echo yes || echo no"), vec!["and-or"]);
    assert_eq!(stmt_names("if true; then echo a && echo b; fi"), vec!["if"]);
}

#[test]
fn fd_duplication_parses() {
    let program = parse("echo err >&2; echo out 2>&1").unwrap();
    assert_eq!(program.stmts.len(), 2);
}

#[test]
fn array_literals_and_methods_parse_as_single_words() {
    let program = parse("a=(x 'y z'); m=([k]=v); a.push(q); m.set(k w)").unwrap();
    assert_eq!(program.stmts.len(), 4);
    assert_eq!(program.stmts[0].name(), "simple");
    if let zrsh::ast::Stmt::Simple(cmd) = &program.stmts[0] {
        assert_eq!(cmd.words.len(), 1);
        assert_eq!(cmd.words[0].raw, "a=(x 'y z')");
    }
}

#[test]
fn catch_always_parse_only_when_adjacent() {
    let program = parse("{ echo a; } catch e { echo b; } always { echo c; }").unwrap();
    assert_eq!(program.stmts.len(), 1);
    if let zrsh::ast::Stmt::Braced { catch, always, .. } = &program.stmts[0] {
        assert!(catch.is_some());
        assert_eq!(catch.as_ref().unwrap().var.as_deref(), Some("e"));
        assert!(always.is_some());
    } else {
        panic!("expected braced statement");
    }

    // On the next line `catch` is an ordinary command (spec 3.2); `{` after a
    // command name is a plain argument, as in POSIX.
    let separated = parse("{ echo a; }\ncatch e { echo b").unwrap();
    if let zrsh::ast::Stmt::Braced { catch, always, .. } = &separated.stmts[0] {
        assert!(catch.is_none());
        assert!(always.is_none());
    } else {
        panic!("expected braced statement");
    }
    assert_eq!(separated.stmts[1].name(), "simple");
}

#[test]
fn glob_modifier_word_parses_as_single_word() {
    let program = parse("*.rs(file & size > 10KiB; sort -age; take 2)").unwrap();
    assert_eq!(program.stmts.len(), 1);
    if let zrsh::ast::Stmt::Simple(cmd) = &program.stmts[0] {
        assert_eq!(cmd.words.len(), 1);
        assert!(cmd.words[0].raw.starts_with("*.rs("));
    }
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

#[test]
fn dollar_single_quote_control_escapes_and_array_placement_errors() {
    assert_eq!(stmt_names("echo $'\\c'' $'\\c\\\\' $(echo $'\\c'')"), vec!["simple"]);
    assert!(parse("a=( inside=() )").is_err());
    assert!(parse("for x in a=(); do echo $x; done").is_err());
    assert!(parse("case a=() in *) echo hi ;; esac").is_err());
    assert!(parse("echo a=(1 2)").is_err());
    assert_eq!(stmt_names("local a=(1 2); readonly b=(3 4)"), vec!["simple", "simple"]);
}

