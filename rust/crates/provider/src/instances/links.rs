//! Link read-mostly entries (instructions, skills) into a managed directory. A port of
//! `internal/symlinks.ts`.

use std::io;
use std::path::Path;

use super::{InstanceError, InstanceResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkStatus {
    Linked,
    AlreadyLinked,
    MissingSource,
    KeptExisting,
}

/// Link `entries` of `source` into `target`. It links what it is told to and nothing else, and
/// never replaces anything already at the destination, so a caller that keeps mutable state out
/// of `entries` can never share it.
pub fn link_static_entries(
    source: &Path,
    target: &Path,
    entries: &[&str],
) -> InstanceResult<Vec<LinkStatus>> {
    link_with(source, target, entries, symlink)
}

fn link_with(
    source: &Path,
    target: &Path,
    entries: &[&str],
    symlink: impl Fn(&Path, &Path, bool) -> io::Result<()>,
) -> InstanceResult<Vec<LinkStatus>> {
    for entry in entries {
        let separator = |c: char| c == '/' || (cfg!(windows) && matches!(c, '\\' | ':'));
        if matches!(*entry, "" | "." | "..") || entry.contains(separator) {
            return Err(InstanceError::Failed(format!(
                "Static entry \"{entry}\" must be a single file or directory name."
            )));
        }
    }
    entries
        .iter()
        .map(|entry| {
            let (from, to) = (source.join(entry), target.join(entry));
            if let Some(existing) = stat_if_present(&to)? {
                let ours = existing.is_symlink() && std::fs::read_link(&to)? == from;
                return Ok(if ours {
                    LinkStatus::AlreadyLinked
                } else {
                    LinkStatus::KeptExisting
                });
            }
            let Some(found) = stat_if_present(&from)? else {
                return Ok(LinkStatus::MissingSource);
            };
            match symlink(&from, &to, found.is_dir()) {
                Ok(()) => Ok(LinkStatus::Linked),
                // On Windows this is a missing privilege.
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
                    ) =>
                {
                    Err(InstanceError::Failed(format!(
                        "Cannot link \"{entry}\": this system does not allow creating symbolic links. \
                         On Windows, enable Developer Mode or run with permission to create symlinks."
                    )))
                }
                Err(error) => Err(error.into()),
            }
        })
        .collect()
}

fn stat_if_present(path: &Path) -> io::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(found) => Ok(Some(found)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn symlink(from: &Path, to: &Path, _directory: bool) -> io::Result<()> {
    std::os::unix::fs::symlink(from, to)
}

#[cfg(windows)]
fn symlink(from: &Path, to: &Path, directory: bool) -> io::Result<()> {
    if directory {
        std::os::windows::fs::symlink_dir(from, to)
    } else {
        std::os::windows::fs::symlink_file(from, to)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // provider-instances.test.ts, "linkStaticEntries".
    #[test]
    fn links_listed_entries_and_never_replaces_anything() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (source, target) = (dir.path().join("source"), dir.path().join("target"));
        std::fs::create_dir_all(source.join("skills"))?;
        std::fs::create_dir(&target)?;
        for file in ["CLAUDE.md", "mine.md", ".credentials.json"] {
            std::fs::write(source.join(file), file)?;
        }
        std::fs::write(target.join("mine.md"), "kept")?;
        let entries = ["CLAUDE.md", "skills", "mine.md", "absent"];
        use LinkStatus::*;
        assert_eq!(
            link_static_entries(&source, &target, &entries)?,
            [Linked, Linked, KeptExisting, MissingSource]
        );
        assert_eq!(
            link_static_entries(&source, &target, &entries)?,
            [AlreadyLinked, AlreadyLinked, KeptExisting, MissingSource]
        );
        assert_eq!(
            std::fs::read_link(target.join("skills"))?,
            source.join("skills")
        );
        assert_eq!(std::fs::read_to_string(target.join("mine.md"))?, "kept");
        assert!(!target.join(".credentials.json").exists());
        Ok(())
    }

    #[test]
    fn refuses_paths_and_explains_a_missing_permission() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        for entry in ["", ".", "..", "a/b", "../x", "a/"] {
            let error = link_static_entries(dir.path(), dir.path(), &[entry]).unwrap_err();
            assert!(error.to_string().contains("single file"), "{entry}");
        }
        std::fs::write(dir.path().join("CLAUDE.md"), "x")?;
        let target = dir.path().join("target");
        std::fs::create_dir(&target)?;
        let denied = |_: &Path, _: &Path, _: bool| Err(io::ErrorKind::PermissionDenied.into());
        let error = link_with(dir.path(), &target, &["CLAUDE.md"], denied).unwrap_err();
        assert!(error.to_string().contains("Developer Mode"), "{error}");
        Ok(())
    }
}
