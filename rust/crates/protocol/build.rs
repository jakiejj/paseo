// Embeds the short build revision (the commit the binary was built from) so every surface that
// shows a version can show `<version>-<revision>`. The JS build scripts pass the same value in
// PASEO_BUILD_REVISION (scripts/lib/build-revision.mjs), so there is one answer per build.
//
// Order matches scripts/build-revision.mjs: an explicit PASEO_BUILD_REVISION, then the jj
// working-copy parent, then git.
use std::process::Command;

fn run(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn short(id: &str) -> String {
    id.chars().take(9).collect()
}

fn from_jj() -> Option<String> {
    // Use @ when it holds changes, else its parent (the commit the work will land on).
    let empty = run("jj", &["log", "-r", "@", "--no-graph", "-T", "empty"])?;
    let rev = if empty == "true" { "@-" } else { "@" };
    run("jj", &["log", "-r", rev, "--no-graph", "-T", "commit_id"]).map(|id| short(&id))
}

fn from_git() -> Option<String> {
    run("git", &["rev-parse", "--short=9", "HEAD"])
}

fn main() {
    println!("cargo:rerun-if-env-changed=PASEO_BUILD_REVISION");
    println!("cargo:rerun-if-changed=../../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../../.jj/repo/op_heads");

    let revision = std::env::var("PASEO_BUILD_REVISION")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| short(s.trim()))
        .or_else(from_jj)
        .or_else(from_git)
        .unwrap_or_default();
    println!("cargo:rustc-env=PASEO_BUILD_REVISION={revision}");
}
