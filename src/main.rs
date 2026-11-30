use zrsh::parser::parse;
use std::process::exit;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 2 {
        eprintln!("Usage: zrsh <script-file>");
        exit(2);
    }
    let script = args[1].clone();
    let src = match std::fs::read_to_string(&script) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("zrsh: cannot read {}: {}", script, e);
            exit(1);
        }
    };
    match parse(&src) {
        Ok(program) => {
            println!("zrsh: parsed program with {} statements", program.stmts.len());
            for (i, stmt) in program.stmts.iter().enumerate() {
                println!("  [{}] {}", i, stmt.name());
            }
        },
        Err(err) => {
            eprintln!("zrsh: parse error: {}", err.message);
            exit(1);
        },
    }
}
