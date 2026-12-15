fn main() {
    const KEY: &str = "PASEO_BUNDLED_CLAUDE_WORKER";
    println!("cargo:rustc-check-cfg=cfg(bundled_claude_worker)");
    println!("cargo:rerun-if-env-changed={KEY}");
    println!("cargo:rerun-if-changed=build.rs");
    if let Some(path) = std::env::var_os(KEY) {
        let path = std::path::Path::new(&path);
        assert!(
            path.is_absolute() && path.is_file(),
            "{KEY} must name an absolute worker file"
        );
        println!("cargo:rerun-if-changed={}", path.display());
        println!("cargo:rustc-cfg=bundled_claude_worker");
    }
}
