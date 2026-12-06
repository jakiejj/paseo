//! Installing skills into agent skill roots (`~/.claude/skills`, ...).
//!
//! Paseo owns a skill directory only when it holds Paseo's manifest. The
//! manifest records the sha256 of every file Paseo wrote, so updates and
//! removals touch only files that are still exactly as Paseo left them. A
//! directory without the manifest (the user's own skill, or another tool's)
//! is a conflict and never touched.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::catalog::Skill;

pub const MANIFEST: &str = ".paseo-rs-managed.json";

#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    /// Relative path → sha256 hex of what Paseo wrote.
    files: BTreeMap<String, String>,
}

/// What a skill root holds under one skill name.
#[derive(Debug)]
pub enum Disk {
    Missing,
    /// Exists but is not Paseo's (no manifest, not a directory, or a symlink).
    Foreign,
    Managed(BTreeMap<String, String>),
}

/// A skill name is one plain path segment.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Only plain relative components, so a tampered manifest cannot reach outside the skill.
fn safe_rel(rel: &str) -> bool {
    !rel.is_empty()
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// Fails when any existing component of `dir/rel` is a symlink.
pub(crate) fn no_symlinks(dir: &Path, rel: &str) -> anyhow::Result<()> {
    let mut p = dir.to_path_buf();
    for c in Path::new(rel).components() {
        p.push(c);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                anyhow::bail!("refusing to follow symlink {}", p.display())
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

pub fn inspect(root: &Path, name: &str) -> anyhow::Result<Disk> {
    let dir = root.join(name);
    let meta = match std::fs::symlink_metadata(&dir) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Disk::Missing),
        Err(e) => return Err(e.into()),
    };
    if !meta.is_dir() {
        return Ok(Disk::Foreign);
    }
    let raw = match std::fs::read(dir.join(MANIFEST)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Disk::Foreign),
        Err(e) => return Err(e.into()),
    };
    match serde_json::from_slice::<Manifest>(&raw) {
        Ok(m) => Ok(Disk::Managed(
            m.files
                .into_iter()
                .filter(|(rel, _)| safe_rel(rel))
                .collect(),
        )),
        Err(_) => Ok(Disk::Foreign),
    }
}

/// Whether every file of `skill` is on disk under `root` with the same content.
pub fn matches(root: &Path, skill: &Skill) -> bool {
    let dir = root.join(&skill.name);
    skill.files.iter().all(|(rel, size)| {
        no_symlinks(&dir, rel).is_ok()
            && std::fs::metadata(dir.join(rel)).is_ok_and(|m| m.len() == *size)
            && std::fs::read(dir.join(rel))
                .is_ok_and(|disk| skill.read(rel).is_ok_and(|bytes| disk == bytes))
    })
}

/// Names under `root` that Paseo manages.
pub fn managed_names(root: &Path) -> anyhow::Result<BTreeSet<String>> {
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = BTreeSet::new();
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if valid_name(&name) && matches!(inspect(root, &name)?, Disk::Managed(_)) {
            out.insert(name);
        }
    }
    Ok(out)
}

/// What [`install`] did.
#[derive(Debug, PartialEq)]
pub enum Installed {
    /// The directory belongs to someone else; nothing was written.
    Foreign,
    Done {
        /// Some file was written or removed.
        changed: bool,
        /// Files the user edited since Paseo wrote them (or created
        /// themselves), left as they are and out of the manifest.
        kept: Vec<String>,
    },
}

/// Write `skill` into `root`. A first install is built in a temp directory
/// next to the target and renamed into place, so a failure leaves nothing
/// behind. An update overwrites only files still exactly as Paseo left them.
pub fn install(root: &Path, skill: &Skill) -> anyhow::Result<Installed> {
    let dir = root.join(&skill.name);
    let previous = match inspect(root, &skill.name)? {
        Disk::Foreign => return Ok(Installed::Foreign),
        Disk::Missing => None,
        Disk::Managed(m) => Some(m),
    };
    // Read everything first (bounded by the catalog's caps) so a read
    // failure leaves the installed copy and its manifest as they were.
    let contents = skill
        .files
        .keys()
        .map(|rel| Ok((rel.as_str(), skill.read(rel)?)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    match previous {
        None => install_fresh(root, &dir, &contents),
        Some(previous) => update(&dir, skill, &contents, previous),
    }
}

fn install_fresh(
    root: &Path,
    dir: &Path,
    contents: &[(&str, Vec<u8>)],
) -> anyhow::Result<Installed> {
    std::fs::create_dir_all(root)?;
    let tmp = paseo_core::fsutil::temp_path(dir);
    let res = (|| {
        std::fs::create_dir(&tmp)?;
        let mut written = BTreeMap::new();
        for (rel, bytes) in contents {
            let path = tmp.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, bytes)?;
            written.insert((*rel).to_string(), sha(bytes));
        }
        let manifest = serde_json::to_vec_pretty(&Manifest { files: written })?;
        std::fs::write(tmp.join(MANIFEST), manifest)?;
        // Fails when something appeared at `dir` meanwhile; that stays untouched.
        std::fs::rename(&tmp, dir)?;
        anyhow::Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    Ok(Installed::Done {
        changed: true,
        kept: Vec::new(),
    })
}

fn update(
    dir: &Path,
    skill: &Skill,
    contents: &[(&str, Vec<u8>)],
    previous: BTreeMap<String, String>,
) -> anyhow::Result<Installed> {
    let mut written = BTreeMap::new();
    let mut kept = Vec::new();
    let mut changed = false;
    for (rel, bytes) in contents {
        no_symlinks(dir, rel)?;
        let path = dir.join(rel);
        let disk = match std::fs::read(&path) {
            Ok(d) => Some(d),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        match disk {
            Some(d) if d == *bytes => {}
            Some(d) if previous.get(*rel) != Some(&sha(&d)) => {
                tracing::warn!(
                    path = %path.display(),
                    "skill file changed since Paseo wrote it; keeping it"
                );
                kept.push((*rel).to_string());
                continue;
            }
            _ => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&path, bytes)?;
                changed = true;
            }
        }
        written.insert((*rel).to_string(), sha(bytes));
    }
    // Files Paseo wrote before that the skill no longer ships, unless edited since.
    let stale: Vec<(String, String)> = previous
        .iter()
        .filter(|(rel, _)| !skill.files.contains_key(*rel))
        .map(|(r, h)| (r.clone(), h.clone()))
        .collect();
    changed |= remove_unchanged(dir, &stale)?;
    if written != previous {
        let manifest = serde_json::to_vec_pretty(&Manifest { files: written })?;
        std::fs::write(dir.join(MANIFEST), manifest)?;
    }
    Ok(Installed::Done { changed, kept })
}

/// Remove Paseo's copy of `name` from `root`: its unchanged files, the
/// manifest, and directories left empty. Edited or added files stay.
pub fn remove(root: &Path, name: &str) -> anyhow::Result<()> {
    let Disk::Managed(files) = inspect(root, name)? else {
        return Ok(());
    };
    let dir = root.join(name);
    let files: Vec<(String, String)> = files.into_iter().collect();
    remove_unchanged(&dir, &files)?;
    std::fs::remove_file(dir.join(MANIFEST))?;
    let _ = std::fs::remove_dir(&dir);
    Ok(())
}

/// Returns whether anything was removed.
fn remove_unchanged(dir: &Path, files: &[(String, String)]) -> anyhow::Result<bool> {
    let mut removed = false;
    let mut parents: BTreeSet<PathBuf> = BTreeSet::new();
    for (rel, hash) in files {
        if no_symlinks(dir, rel).is_err() {
            continue;
        }
        let path = dir.join(rel);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if sha(&bytes) != *hash {
            continue;
        }
        std::fs::remove_file(&path)?;
        removed = true;
        let mut p = Path::new(rel).parent();
        while let Some(d) = p.filter(|d| !d.as_os_str().is_empty()) {
            parents.insert(d.to_path_buf());
            p = d.parent();
        }
    }
    // Deepest first; non-empty directories stay.
    let mut parents: Vec<PathBuf> = parents.into_iter().collect();
    parents.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for p in parents {
        let _ = std::fs::remove_dir(dir.join(p));
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(files: &[(&str, &str)]) -> Skill {
        Skill::in_memory(
            "demo",
            "",
            true,
            files
                .iter()
                .map(|(r, t)| ((*r).to_string(), t.as_bytes().to_vec()))
                .collect(),
        )
    }

    fn done(r: anyhow::Result<Installed>) -> anyhow::Result<Vec<String>> {
        match r? {
            Installed::Done { kept, .. } => Ok(kept),
            Installed::Foreign => anyhow::bail!("foreign"),
        }
    }

    #[test]
    fn install_update_remove_keeps_user_edits() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let r = root.path();
        let v1 = skill(&[("SKILL.md", "one"), ("refs/a.md", "a"), ("refs/b.md", "b")]);
        assert!(done(install(r, &v1))?.is_empty());
        assert!(matches(r, &v1));
        assert_eq!(managed_names(r)?, BTreeSet::from(["demo".to_string()]));

        // The user edits b; v2 drops a and b.
        std::fs::write(r.join("demo/refs/b.md"), "mine")?;
        let v2 = skill(&[("SKILL.md", "two")]);
        assert!(!matches(r, &v2));
        assert!(done(install(r, &v2))?.is_empty());
        assert!(matches(r, &v2));
        assert!(!r.join("demo/refs/a.md").exists());
        assert_eq!(std::fs::read_to_string(r.join("demo/refs/b.md"))?, "mine");

        // A user file inside the skill survives removal, and so does the directory.
        std::fs::write(r.join("demo/notes.md"), "keep")?;
        remove(r, "demo")?;
        assert!(!r.join("demo/SKILL.md").exists());
        assert!(!r.join("demo").join(MANIFEST).exists());
        assert!(r.join("demo/notes.md").exists());
        assert!(managed_names(r)?.is_empty());
        Ok(())
    }

    #[test]
    fn foreign_directory_is_left_alone() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let r = root.path();
        std::fs::create_dir_all(r.join("demo"))?;
        std::fs::write(r.join("demo/SKILL.md"), "user's own")?;
        assert_eq!(
            install(r, &skill(&[("SKILL.md", "ours")]))?,
            Installed::Foreign
        );
        remove(r, "demo")?;
        assert_eq!(
            std::fs::read_to_string(r.join("demo/SKILL.md"))?,
            "user's own"
        );
        Ok(())
    }

    #[test]
    fn update_keeps_files_the_user_edited() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let r = root.path();
        let v1 = skill(&[("SKILL.md", "one"), ("refs/a.md", "a")]);
        done(install(r, &v1))?;
        std::fs::write(r.join("demo/SKILL.md"), "my edit")?;
        // A file the user put where v2 now ships one.
        std::fs::write(r.join("demo/refs/new.md"), "mine too")?;
        let v2 = skill(&[
            ("SKILL.md", "two"),
            ("refs/a.md", "a2"),
            ("refs/new.md", "n"),
        ]);
        let mut kept = done(install(r, &v2))?;
        kept.sort();
        assert_eq!(kept, ["SKILL.md", "refs/new.md"]);
        assert_eq!(std::fs::read_to_string(r.join("demo/SKILL.md"))?, "my edit");
        assert_eq!(
            std::fs::read_to_string(r.join("demo/refs/new.md"))?,
            "mine too"
        );
        // Unedited files still update.
        assert_eq!(std::fs::read_to_string(r.join("demo/refs/a.md"))?, "a2");
        // The edit is the user's now: kept on every later update, and on removal.
        assert_eq!(done(install(r, &v2))?.len(), 2);
        assert_eq!(std::fs::read_to_string(r.join("demo/SKILL.md"))?, "my edit");
        remove(r, "demo")?;
        assert_eq!(std::fs::read_to_string(r.join("demo/SKILL.md"))?, "my edit");
        assert!(!r.join("demo/refs/a.md").exists());
        Ok(())
    }

    #[test]
    fn failed_first_install_leaves_nothing() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let r = root.path();
        // `a` is both a file and a directory: the write of one fails.
        let bad = skill(&[("SKILL.md", "x"), ("a", "file"), ("a/b", "nested")]);
        assert!(install(r, &bad).is_err());
        assert!(matches!(inspect(r, "demo")?, Disk::Missing));
        assert_eq!(std::fs::read_dir(r)?.count(), 0, "temp dir left behind");
        let good = skill(&[("SKILL.md", "x")]);
        done(install(r, &good))?;
        assert!(matches(r, &good));
        assert!(matches!(inspect(r, "demo")?, Disk::Managed(_)));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_bad_manifests_never_escape() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let r = root.path();
        std::fs::write(outside.path().join("x"), "x")?;
        let x_sha = sha(b"x");

        // A manifest naming a path outside the skill is ignored.
        std::fs::create_dir_all(r.join("demo"))?;
        let evil = format!(
            r#"{{"files":{{"../../{}/x":"{x_sha}"}}}}"#,
            outside.path().display()
        );
        std::fs::write(r.join("demo").join(MANIFEST), evil)?;
        remove(r, "demo")?;
        assert!(outside.path().join("x").exists());

        // A symlinked directory inside the skill is not written through.
        std::fs::create_dir_all(r.join("demo"))?;
        std::fs::write(r.join("demo").join(MANIFEST), r#"{"files":{}}"#)?;
        std::os::unix::fs::symlink(outside.path(), r.join("demo/refs"))?;
        assert!(install(r, &skill(&[("refs/x", "pwned")])).is_err());
        assert_eq!(std::fs::read_to_string(outside.path().join("x"))?, "x");
        Ok(())
    }
}
