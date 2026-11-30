//! Cost of the daemon's vt100 mirror alone (what the pty reader thread does per
//! read). `cargo test --release -p paseo-bench --test vt100_parse -- --ignored --nocapture`

use std::time::Instant;

fn run(label: &str, chunk: &[u8], total: usize, scrollback: usize) {
    let nz = |v: u16| std::num::NonZeroU16::new(v).expect("nonzero");
    let mut p = vt100::Parser::new(nz(40), nz(120), scrollback);
    let t = Instant::now();
    let mut n = 0;
    while n < total {
        p.process(chunk);
        n += chunk.len();
    }
    let s = t.elapsed().as_secs_f64();
    println!(
        "{label:<40} scrollback={scrollback:<6} {:>8.1} MB/s",
        n as f64 / s / 1e6
    );
}

#[test]
#[ignore]
fn vt100_mirror_throughput() {
    let yes = b"y\r\n".repeat(1365);
    let mut log = Vec::new();
    for i in 0..40u32 {
        log.extend_from_slice(
            format!(
                "{i:>8} \x1b[32m   Compiling\x1b[0m crate-{} v0.{}.{} (/home/user/src/project/crates/module_{}/src/lib.rs:{}:{})\r\n",
                i % 97, i % 13, i % 7, i % 211, i % 1000, i % 80
            )
            .as_bytes(),
        );
    }
    let total = 40 << 20;
    for sb in [0, 1000, 10_000] {
        run("yes (y\\r\\n, 4 KiB reads)", &yes, total, sb);
        run("build log (~110 B lines, SGR)", &log, total, sb);
    }
}
