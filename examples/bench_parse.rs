//! Parser microbenchmark: `cargo run --release --example bench_parse [iterations]`.

use std::hint::black_box;
use std::time::Instant;
use zrsh::parse;

fn main() {
    let iterations: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(200);
    let block = concat!(
        "if [ $x -gt 1 ]; then echo yes; else echo no; fi\n",
        "for v in a b c; do echo $v; done\n",
        "while [ $i -lt 3 ]; do i=$((i+1)); done\n",
        "case $x in a) echo a ;; *) echo other ;; esac\n",
    );
    let script = block.repeat(20);
    let started = Instant::now();
    let mut statements = 0usize;
    for _ in 0..iterations {
        let program = parse(black_box(&script)).expect("fixture should parse");
        statements += program.stmts.len();
    }
    let elapsed = started.elapsed();
    let seconds = elapsed.as_secs_f64();
    println!("script bytes:       {}", script.len());
    println!("statements / iter:  {}", statements / iterations);
    println!("parse us / iter:    {:.1}", seconds * 1_000_000.0 / iterations as f64);
    println!("parse throughput:   {:.1} MB/s", script.len() as f64 * iterations as f64 / seconds / 1e6);
}
