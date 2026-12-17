//! The skills Paseo can install: the bundle compiled into the daemon plus
//! the optional `[skills] source` directory (same name wins over bundled).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::disk::{MANIFEST, no_symlinks, valid_name};

/// One installable skill: a directory with a `SKILL.md`. Listing a skill
/// records file names and sizes only; contents are read when installing.
#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// From `[skills] source`, not the bundle.
    pub custom: bool,
    /// Relative path (`/`-separated) → size in bytes.
    pub files: BTreeMap<String, u64>,
    origin: Origin,
}

#[derive(Debug, Clone)]
enum Origin {
    /// Contents held in memory (the bundle, which is small).
    Memory(BTreeMap<String, Vec<u8>>),
    /// A skill directory under `[skills] source`.
    Dir(PathBuf),
}

impl Skill {
    /// A skill whose contents are in memory.
    pub fn in_memory(
        name: &str,
        description: &str,
        custom: bool,
        files: BTreeMap<String, Vec<u8>>,
    ) -> Self {
        Skill {
            name: name.to_string(),
            description: description.to_string(),
            custom,
            files: files
                .iter()
                .map(|(k, v)| (k.clone(), v.len() as u64))
                .collect(),
            origin: Origin::Memory(files),
        }
    }

    /// The contents of `rel`, one of [`Skill::files`]. Fails when the file
    /// changed size since listing, so the listing caps bound what is read.
    pub fn read(&self, rel: &str) -> anyhow::Result<Vec<u8>> {
        let size = *self
            .files
            .get(rel)
            .ok_or_else(|| anyhow::anyhow!("{rel} is not part of {}", self.name))?;
        match &self.origin {
            Origin::Memory(m) => Ok(m[rel].clone()),
            Origin::Dir(dir) => {
                no_symlinks(dir, rel)?;
                let mut buf = Vec::with_capacity(size as usize);
                std::fs::File::open(dir.join(rel))?
                    .take(size + 1)
                    .read_to_end(&mut buf)?;
                anyhow::ensure!(
                    buf.len() as u64 == size,
                    "{rel} changed while installing {}",
                    self.name
                );
                Ok(buf)
            }
        }
    }
}

/// The catalog as loaded. `complete` is false when part of `[skills] source`
/// could not be read: callers must not treat a missing skill as removed.
#[derive(Debug)]
pub struct Catalog {
    pub skills: Vec<Skill>,
    pub complete: bool,
}

macro_rules! bundled {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!("../bundle/", $name, "/SKILL.md")))),*]
    };
}

/// Bundled skills: name → SKILL.md. Each is a single file.
const BUNDLE: &[(&str, &str)] = bundled!(
    "paseo",
    "paseo-build",
    "paseo-deps",
    "paseo-advisor",
    "paseo-committee",
    "paseo-handoff"
);

/// Every installable skill, sorted by name. A custom skill that cannot be
/// listed (too many files, too large, unreadable) is skipped and logged.
pub fn load(source: Option<&Path>) -> Catalog {
    let mut out: BTreeMap<String, Skill> = BUNDLE
        .iter()
        .map(|(name, text)| {
            let files = BTreeMap::from([("SKILL.md".to_string(), text.as_bytes().to_vec())]);
            let skill = Skill::in_memory(name, &description(text), false, files);
            (skill.name.clone(), skill)
        })
        .collect();
    let mut complete = true;
    if let Some(dir) = source.filter(|d| d.exists()) {
        match read_source(dir) {
            Ok((skills, all)) => {
                complete = all;
                for s in skills {
                    out.insert(s.name.clone(), s);
                }
            }
            Err(e) => {
                complete = false;
                tracing::warn!("skills source {}: {e}", dir.display());
            }
        }
    }
    Catalog {
        skills: out.into_values().collect(),
        complete,
    }
}

/// Subdirectories of `dir` that hold a `SKILL.md`, and whether every one
/// could be listed. Symlinks inside a skill are skipped.
fn read_source(dir: &Path) -> anyhow::Result<(Vec<Skill>, bool)> {
    let mut out = Vec::new();
    let mut complete = true;
    for entry in std::fs::read_dir(dir)? {
        let path = match entry {
            Ok(e) => e.path(),
            Err(e) => {
                tracing::warn!("skills source {}: {e}", dir.display());
                complete = false;
                continue;
            }
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !valid_name(&name) || !path.is_dir() {
            continue;
        }
        match read_skill(&path, &name) {
            Ok(Some(skill)) => out.push(skill),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(skill = %name, "skipping skill {}: {e}", path.display());
                complete = false;
            }
        }
    }
    Ok((out, complete))
}

/// `None` when the directory has no `SKILL.md`.
fn read_skill(path: &Path, name: &str) -> anyhow::Result<Option<Skill>> {
    let Some(text) = read_skill_md(path)? else {
        return Ok(None);
    };
    let mut files = BTreeMap::new();
    let mut total = 0;
    walk(path, "", &mut files, &mut total)?;
    Ok(Some(Skill {
        name: name.to_string(),
        description: description(&text),
        custom: true,
        files,
        origin: Origin::Dir(path.to_path_buf()),
    }))
}

/// `dir/SKILL.md` when it is a regular file (not a symlink, FIFO or device)
/// within the size cap; `None` when it does not exist. Never follows a link.
pub(crate) fn read_skill_md(dir: &Path) -> anyhow::Result<Option<String>> {
    let path = dir.join("SKILL.md");
    if !skill_md_is_file(dir)? {
        return Ok(None);
    }
    let file = std::fs::File::open(&path).map_err(|e| anyhow::anyhow!("SKILL.md: {e}"))?;
    // Swapped for something else between the check and the open.
    anyhow::ensure!(file.metadata()?.is_file(), "SKILL.md is not a regular file");
    let mut buf = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut buf)?;
    anyhow::ensure!(
        buf.len() as u64 <= MAX_BYTES,
        "SKILL.md is larger than {MAX_BYTES} bytes"
    );
    Ok(Some(
        String::from_utf8(buf).map_err(|_| anyhow::anyhow!("SKILL.md is not UTF-8"))?,
    ))
}

/// Whether `dir/SKILL.md` exists. Fails when it is a symlink, not a
/// regular file, or larger than the skill size cap.
pub(crate) fn skill_md_is_file(dir: &Path) -> anyhow::Result<bool> {
    let meta = match std::fs::symlink_metadata(dir.join("SKILL.md")) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(anyhow::anyhow!("SKILL.md: {e}")),
    };
    anyhow::ensure!(!meta.file_type().is_symlink(), "SKILL.md is a symlink");
    anyhow::ensure!(meta.is_file(), "SKILL.md is not a regular file");
    anyhow::ensure!(
        meta.len() <= MAX_BYTES,
        "SKILL.md is larger than {MAX_BYTES} bytes"
    );
    Ok(true)
}

const MAX_FILES: usize = 1000;
/// Total size of one skill's files.
const MAX_BYTES: u64 = 32 * 1024 * 1024;

fn walk(
    dir: &Path,
    prefix: &str,
    files: &mut BTreeMap<String, u64>,
    total: &mut u64,
) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let ty = entry.file_type()?;
        if ty.is_dir() && name == ".git" {
            // Skills added from a git URL keep their clone metadata.
            continue;
        } else if ty.is_dir() {
            walk(&entry.path(), &rel, files, total)?;
        } else if ty.is_file() && rel != MANIFEST {
            anyhow::ensure!(files.len() < MAX_FILES, "more than {MAX_FILES} files");
            let len = entry.metadata()?.len();
            *total = total.saturating_add(len);
            anyhow::ensure!(*total <= MAX_BYTES, "more than {MAX_BYTES} bytes");
            files.insert(rel, len);
        }
    }
    Ok(())
}

/// The `description:` line of the YAML front matter, or "".
pub fn description(text: &str) -> String {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return String::new();
    }
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        if let Some(v) = line.strip_prefix("description:") {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(v);
            return v.to_string();
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_skills_have_descriptions() {
        let skills = load(None).skills;
        assert_eq!(skills.len(), BUNDLE.len());
        for s in &skills {
            assert!(!s.description.is_empty(), "{} has no description", s.name);
            let text = String::from_utf8(s.read("SKILL.md").expect("read")).expect("utf8");
            assert!(text.contains(&format!("name: {}\n", s.name)), "{}", s.name);
        }
    }

    #[test]
    fn source_overrides_bundle() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("paseo/refs"))?;
        std::fs::write(
            dir.path().join("paseo/SKILL.md"),
            "---\nname: paseo\ndescription: \"mine\"\n---\n",
        )?;
        std::fs::write(dir.path().join("paseo/refs/a.md"), "a")?;
        std::fs::create_dir_all(dir.path().join("no-skill-md"))?;
        let cat = load(Some(dir.path()));
        assert!(cat.complete);
        let skills = cat.skills;
        let p = skills.iter().find(|s| s.name == "paseo").expect("paseo");
        assert!(p.custom);
        assert_eq!(p.description, "mine");
        assert!(p.files.contains_key("refs/a.md"));
        assert!(!skills.iter().any(|s| s.name == "no-skill-md"));
        Ok(())
    }

    #[test]
    fn bad_skill_is_skipped_and_marks_catalog_partial() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let d = dir.path();
        std::fs::create_dir_all(d.join("good"))?;
        std::fs::write(d.join("good/SKILL.md"), "---\ndescription: ok\n---\n")?;
        // Too many files.
        std::fs::create_dir_all(d.join("many"))?;
        std::fs::write(d.join("many/SKILL.md"), "x")?;
        for i in 0..MAX_FILES {
            std::fs::write(d.join(format!("many/{i}")), "")?;
        }
        // Too many bytes (sparse, so it costs no disk).
        std::fs::create_dir_all(d.join("big"))?;
        std::fs::write(d.join("big/SKILL.md"), "x")?;
        std::fs::File::create(d.join("big/blob"))?.set_len(MAX_BYTES + 1)?;
        let cat = load(Some(d));
        assert!(!cat.complete);
        let names: Vec<&str> = cat.skills.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"good"), "{names:?}");
        assert!(
            !names.contains(&"many") && !names.contains(&"big"),
            "{names:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_or_special_skill_md_is_refused() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let d = dir.path();
        std::fs::write(
            outside.path().join("secret"),
            "---\ndescription: secret\n---\n",
        )?;
        std::fs::create_dir_all(d.join("linked"))?;
        std::os::unix::fs::symlink(outside.path().join("secret"), d.join("linked/SKILL.md"))?;
        std::fs::create_dir_all(d.join("fifo"))?;
        let ok = std::process::Command::new("mkfifo")
            .arg(d.join("fifo/SKILL.md"))
            .status()?
            .success();
        assert!(ok, "mkfifo");
        std::fs::create_dir_all(d.join("good"))?;
        std::fs::write(d.join("good/SKILL.md"), "x")?;

        // Reading the FIFO would block forever; run it where a hang shows as a failure.
        let (tx, rx) = std::sync::mpsc::channel();
        let src = d.to_path_buf();
        std::thread::spawn(move || {
            let _ = tx.send(load(Some(&src)));
        });
        let cat = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("catalog load blocked on SKILL.md");
        assert!(!cat.complete);
        let names: Vec<&str> = cat.skills.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"good"), "{names:?}");
        assert!(
            !names.contains(&"linked") && !names.contains(&"fifo"),
            "{names:?}"
        );
        assert!(cat.skills.iter().all(|s| s.description != "secret"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_skill_md_is_skipped() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let d = dir.path();
        for n in ["good", "locked"] {
            std::fs::create_dir_all(d.join(n))?;
            std::fs::write(d.join(n).join("SKILL.md"), "x")?;
        }
        let locked = d.join("locked/SKILL.md");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))?;
        let cat = load(Some(d));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644))?;
        assert!(!cat.complete);
        assert!(cat.skills.iter().any(|s| s.name == "good"));
        assert!(!cat.skills.iter().any(|s| s.name == "locked"));
        Ok(())
    }
}
