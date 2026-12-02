//! `paseo-codegen ts [--out DIR] [--check]`: write (or check) the generated
//! TypeScript in `rust/client-ts/src/generated`.

use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "usage: paseo-codegen ts [--out DIR] [--check]";

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<ExitCode> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("ts") {
        eprintln!("{USAGE}");
        return Ok(ExitCode::from(2));
    }
    let mut out = paseo_codegen::default_out_dir();
    let mut check = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--check" => check = true,
            "--out" => match args.next() {
                Some(d) => out = PathBuf::from(d),
                None => {
                    eprintln!("{USAGE}");
                    return Ok(ExitCode::from(2));
                }
            },
            _ => {
                eprintln!("{USAGE}");
                return Ok(ExitCode::from(2));
            }
        }
    }
    let reg = paseo_codegen::load_registry().await?;
    let (files, report) = paseo_codegen::generate(&reg);
    if !report.renamed.is_empty() {
        eprintln!(
            "note: names shared by different Rust types, qualified by method: {}",
            report.renamed.join(", ")
        );
    }
    if !report.topics_without_events.is_empty() {
        eprintln!(
            "note: topics without snapshot/delta types (Registry::topic_events): {}",
            report.topics_without_events.join(", ")
        );
    }
    if !report.untyped.is_empty() {
        eprintln!(
            "note: methods with untyped params or result: {}",
            report.untyped.join(", ")
        );
    }
    if check {
        let diffs = paseo_codegen::diff(&out, &files)?;
        if diffs.is_empty() {
            println!("{} is up to date", out.display());
            return Ok(ExitCode::SUCCESS);
        }
        for d in diffs {
            eprintln!("{d}");
        }
        eprintln!("generated TypeScript is stale; run `cargo run -p paseo-codegen -- ts` in rust/");
        return Ok(ExitCode::FAILURE);
    }
    paseo_codegen::write(&out, &files)?;
    println!("wrote {}", out.display());
    Ok(ExitCode::SUCCESS)
}
