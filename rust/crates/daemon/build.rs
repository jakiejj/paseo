// Sets PASEO_HOLDER_CODE, the agent session holder's code id (src/holder_code.rs): an upgrade
// refreshes the holder only when the candidate's id differs from the running holder's.
#[path = "src/holder_code.rs"]
mod holder_code;

use std::path::Path;

fn main() {
    const WORKER: &str = "PASEO_BUNDLED_CLAUDE_WORKER";
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let workspace = Path::new(&manifest).join("../..");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/holder_code.rs");
    let inputs = holder_code::inputs(&workspace).unwrap_or_else(|e| panic!("holder code: {e}"));
    for input in &inputs {
        println!("cargo:rerun-if-changed={}", workspace.join(input).display());
    }
    // paseo-agents embeds the worker file (its build.rs).
    println!("cargo:rerun-if-env-changed={WORKER}");
    let worker = match std::env::var_os(WORKER) {
        Some(path) => {
            println!("cargo:rerun-if-changed={}", Path::new(&path).display());
            std::fs::read(&path).unwrap_or_else(|e| panic!("{WORKER}: {e}"))
        }
        None => Vec::new(),
    };
    // The daemon's features decide what its dependencies compile in.
    let mut features: Vec<String> = std::env::vars()
        .filter_map(|(k, _)| k.strip_prefix("CARGO_FEATURE_").map(str::to_owned))
        .collect();
    features.sort();
    let features = features.join(",");
    let id = holder_code::holder_code(
        &workspace,
        &[
            ("claude-worker", &worker),
            ("features", features.as_bytes()),
        ],
    )
    .unwrap_or_else(|e| panic!("holder code: {e}"));
    println!("cargo:rustc-env=PASEO_HOLDER_CODE={id}");
}
