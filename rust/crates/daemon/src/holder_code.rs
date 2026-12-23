//! The agent session holder's code id: a hash of the source the holder
//! process (`paseo daemon holder-run`) runs, so an upgrade refreshes the
//! holder only when that code changed, not on every commit.
//!
//! `build.rs` includes this file and computes the id at build time; the lib
//! compiles it only for its tests. It hashes the contents of every file under
//! the holder's workspace crates (the [`ROOTS`] and their workspace
//! dependencies, read from the `Cargo.toml` files, without dev-dependencies
//! and each crate's top-level `tests`, `benches` and `examples`), the daemon
//! files in [`DAEMON_FILES`], the workspace manifest and `Cargo.lock`, plus
//! what the caller adds (the enabled features).
//! Paths are hashed relative to the workspace, so every host building the
//! same commit gets the same id.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The workspace crates `src/holder_owner.rs` calls into.
pub const ROOTS: &[&str] = &[
    "paseo-agents",
    "paseo-provider",
    "paseo-forge",
    "paseo-plugins",
    "paseo-workspaces",
];
/// Daemon files the holder runs, relative to the workspace (`rust/`). The
/// daemon manifest picks the features its dependencies build with.
pub const DAEMON_FILES: &[&str] = &[
    "crates/daemon/Cargo.toml",
    "crates/daemon/src/holder_owner.rs",
];
/// Dependency versions and build profiles.
const WORKSPACE_FILES: &[&str] = &["Cargo.toml", "Cargo.lock"];
/// Top-level crate directories the holder binary never contains.
const SKIP_TOP: &[&str] = &["tests", "benches", "examples"];
/// Directories skipped at any depth.
const SKIP_ANY: &[&str] = &["target", "node_modules"];

/// What the id covers: files and crate entries (a file or a directory),
/// relative to the workspace. `build.rs` watches each.
pub fn inputs(workspace: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out: Vec<PathBuf> = WORKSPACE_FILES
        .iter()
        .chain(DAEMON_FILES)
        .map(PathBuf::from)
        .collect();
    for dir in crate_dirs(workspace)? {
        let entries = std::fs::read_dir(workspace.join(&dir))
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !skipped(&name) && !SKIP_TOP.contains(&name.as_str()) {
                out.push(dir.join(name));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// The id: `holder-` and 16 hex digits. `extra` is labelled content the
/// sources do not show, hashed after them.
pub fn holder_code(workspace: &Path, extra: &[(&str, &[u8])]) -> Result<String, String> {
    let mut files = Vec::new();
    for input in inputs(workspace)? {
        collect(workspace, &input, &mut files)?;
    }
    files.sort();
    let mut hash = Sha256::new();
    for file in files {
        let contents =
            std::fs::read(workspace.join(&file)).map_err(|e| format!("{}: {e}", file.display()))?;
        let name: Vec<String> = file
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        feed(&mut hash, name.join("/").as_bytes(), &contents);
    }
    for (label, contents) in extra {
        feed(&mut hash, format!("extra:{label}").as_bytes(), contents);
    }
    let digest = hash.finalize();
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("holder-{hex}"))
}

fn feed(hash: &mut Sha256, name: &[u8], contents: &[u8]) {
    hash.update((name.len() as u64).to_le_bytes());
    hash.update(name);
    hash.update((contents.len() as u64).to_le_bytes());
    hash.update(contents);
}

fn skipped(name: &str) -> bool {
    name.starts_with('.') || SKIP_ANY.contains(&name)
}

/// Every file under `rel` (a file or a directory).
fn collect(workspace: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let path = workspace.join(rel);
    let meta = std::fs::metadata(&path).map_err(|e| format!("{}: {e}", rel.display()))?;
    if !meta.is_dir() {
        out.push(rel.to_path_buf());
        return Ok(());
    }
    for entry in std::fs::read_dir(&path).map_err(|e| format!("{}: {e}", rel.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !skipped(&name) {
            collect(workspace, &rel.join(name), out)?;
        }
    }
    Ok(())
}

/// The [`ROOTS`] and their workspace dependencies, as crate directories
/// relative to the workspace.
fn crate_dirs(workspace: &Path) -> Result<BTreeSet<PathBuf>, String> {
    let root = manifest(&workspace.join("Cargo.toml"))?;
    // Workspace dependency name to its crate directory.
    let mut paths = BTreeMap::new();
    if let Some(deps) = root
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table)
    {
        for (name, dep) in deps {
            if let Some(path) = dep.get("path").and_then(toml::Value::as_str) {
                paths.insert(name.clone(), normalize(Path::new(path)));
            }
        }
    }
    let mut dirs = BTreeSet::new();
    let mut todo = Vec::new();
    for root in ROOTS {
        todo.push(
            paths
                .get(*root)
                .cloned()
                .ok_or_else(|| format!("{root} is not a workspace dependency"))?,
        );
    }
    while let Some(dir) = todo.pop() {
        if !dirs.insert(dir.clone()) {
            continue;
        }
        let crate_manifest = manifest(&workspace.join(&dir).join("Cargo.toml"))?;
        for (name, dep) in dependencies(&crate_manifest) {
            if dep.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                if let Some(path) = paths.get(name) {
                    todo.push(path.clone());
                }
            } else if let Some(path) = dep.get("path").and_then(toml::Value::as_str) {
                todo.push(normalize(&dir.join(path)));
            }
        }
    }
    Ok(dirs)
}

/// A crate's normal and build dependencies, target-specific ones included.
fn dependencies(manifest: &toml::Value) -> Vec<(&String, &toml::Value)> {
    let targets = manifest
        .get("target")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|t| t.values());
    std::iter::once(manifest)
        .chain(targets)
        .flat_map(|table| {
            ["dependencies", "build-dependencies"]
                .into_iter()
                .filter_map(|key| table.get(key).and_then(toml::Value::as_table))
        })
        .flat_map(|deps| deps.iter())
        .collect()
}

fn manifest(path: &Path) -> Result<toml::Value, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// `crates/a/../b` to `crates/b`.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    /// A workspace shaped like `rust/`: the holder's crates, a crate only
    /// the daemon uses, and the daemon.
    fn workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        write(
            root,
            "Cargo.toml",
            r#"[workspace]
members = ["crates/*"]
[workspace.dependencies]
paseo-agents = { path = "crates/agents" }
paseo-provider = { path = "crates/provider" }
paseo-claude = { path = "crates/claude" }
paseo-codex = { path = "crates/codex" }
paseo-core = { path = "crates/core" }
paseo-forge = { path = "crates/forge" }
paseo-plugins = { path = "crates/plugins" }
paseo-workspaces = { path = "crates/workspaces" }
paseo-terminals = { path = "crates/terminals" }
"#,
        );
        write(root, "Cargo.lock", "version = 4\n");
        write(
            root,
            "crates/agents/Cargo.toml",
            "[dependencies]\npaseo-core.workspace = true\npaseo-claude.workspace = true\npaseo-codex.workspace = true\n[dev-dependencies]\npaseo-terminals.workspace = true\n",
        );
        write(root, "crates/agents/src/lib.rs", "pub fn agents() {}\n");
        write(root, "crates/agents/tests/it.rs", "#[test] fn t() {}\n");
        write(
            root,
            "crates/plugins/Cargo.toml",
            "[target.'cfg(unix)'.dependencies]\nspeech = { path = \"../speech\" }\n",
        );
        write(root, "crates/provider/Cargo.toml", "\n");
        write(root, "crates/provider/src/lib.rs", "\n");
        write(
            root,
            "crates/claude/Cargo.toml",
            "[dependencies]\npaseo-provider.workspace = true\n",
        );
        write(root, "crates/claude/src/lib.rs", "\n");
        write(
            root,
            "crates/codex/Cargo.toml",
            "[dependencies]\npaseo-provider.workspace = true\n",
        );
        write(root, "crates/codex/src/lib.rs", "\n");
        write(root, "crates/forge/Cargo.toml", "\n");
        write(root, "crates/forge/src/lib.rs", "\n");
        write(root, "crates/plugins/src/lib.rs", "\n");
        write(root, "crates/speech/Cargo.toml", "\n");
        write(root, "crates/speech/src/lib.rs", "\n");
        write(root, "crates/workspaces/Cargo.toml", "\n");
        write(root, "crates/workspaces/src/lib.rs", "\n");
        write(root, "crates/core/Cargo.toml", "\n");
        write(root, "crates/core/src/lib.rs", "pub fn core() {}\n");
        write(root, "crates/terminals/Cargo.toml", "\n");
        write(root, "crates/terminals/src/lib.rs", "\n");
        write(root, "crates/daemon/Cargo.toml", "\n");
        write(root, "crates/daemon/src/holder_owner.rs", "\n");
        write(root, "crates/daemon/src/main.rs", "fn main() {}\n");
        dir
    }

    fn id(root: &Path) -> String {
        holder_code(root, &[("features", b"A")]).expect("holder code")
    }

    #[test]
    fn changes_with_the_holder_code_only() {
        let dir = workspace();
        let root = dir.path();
        let base = id(root);
        assert!(base.starts_with("holder-") && base.len() == 23, "{base}");
        assert_eq!(id(root), base, "deterministic");

        // Not in the holder: the daemon's own code, a crate only the daemon
        // or a holder crate's tests use, tests, docs, the app, editor files.
        for (rel, text) in [
            ("crates/daemon/src/main.rs", "fn main() { changed() }\n"),
            ("crates/terminals/src/lib.rs", "pub fn changed() {}\n"),
            ("crates/agents/tests/it.rs", "#[test] fn changed() {}\n"),
            ("crates/agents/.lib.rs.swp", "junk"),
            ("crates/agents/target/debug/out", "junk"),
            ("docs/rs-deploy.md", "changed"),
            ("packages/app/src/app.ts", "changed"),
            ("scripts/rs-ci.sh", "changed"),
        ] {
            write(root, rel, text);
            assert_eq!(id(root), base, "{rel} changed the holder code");
        }

        // In the holder: each changes the id, and putting it back restores it.
        for rel in [
            "crates/agents/src/lib.rs",
            "crates/provider/src/lib.rs",
            "crates/claude/src/lib.rs",
            "crates/codex/src/lib.rs",
            "crates/core/src/lib.rs",
            "crates/forge/src/lib.rs",
            "crates/plugins/src/lib.rs",
            "crates/speech/src/lib.rs",
            "crates/workspaces/src/lib.rs",
            "crates/daemon/src/holder_owner.rs",
            "crates/daemon/Cargo.toml",
            "Cargo.lock",
        ] {
            let before = std::fs::read_to_string(root.join(rel)).expect("read");
            write(root, rel, &format!("{before}// changed\n"));
            assert_ne!(id(root), base, "{rel} did not change the holder code");
            write(root, rel, &before);
            assert_eq!(id(root), base, "{rel} restored");
        }
        write(root, "crates/agents/src/new.rs", "\n");
        assert_ne!(id(root), base, "a new holder file");
        std::fs::remove_file(root.join("crates/agents/src/new.rs")).expect("rm");

        // What the caller adds.
        assert_ne!(
            holder_code(root, &[("features", b"A,B")]).expect("holder code"),
            base
        );
    }

    /// The real workspace resolves: the holder crates exist and the daemon's
    /// own crates stay out.
    #[test]
    fn covers_the_holder_crates() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let inputs = inputs(&workspace).expect("inputs");
        for dir in [
            "provider",
            "claude",
            "codex",
            "agents",
            "core",
            "forge",
            "protocol",
            "plugins",
            "workspaces",
        ] {
            let src = PathBuf::from(format!("crates/{dir}/src"));
            assert!(
                inputs.contains(&src),
                "{} missing: {inputs:?}",
                src.display()
            );
        }
        for dir in [
            "daemon/src/main.rs",
            "terminals",
            "cluster",
            "mcp",
            "agents/tests",
        ] {
            assert!(
                !inputs
                    .iter()
                    .any(|p| p.starts_with(format!("crates/{dir}"))),
                "{dir} is not holder code: {inputs:?}"
            );
        }
        assert!(holder_code(&workspace, &[]).is_ok());
    }
}
