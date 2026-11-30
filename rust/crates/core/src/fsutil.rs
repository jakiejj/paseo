//! Private files: created `0600` (dirs `0700`) on Unix, written atomically.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// `OpenOptions` that create files `0600` on Unix. Add the access flags.
pub fn private_options() -> OpenOptions {
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

/// Create `dir` if needed and make it `0700`.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    restrict(dir, 0o700)
}

/// A sibling temp path for an atomic write of `target`:
/// `.paseo-tmp-<random>.tmp` in the same directory. The name does not embed
/// the target's, so a target near the 255-byte name limit still works.
pub fn temp_path(target: &Path) -> PathBuf {
    target.with_file_name(format!(".paseo-tmp-{}.tmp", crate::ids::secret(6)))
}

/// Write `contents` to `path` with mode `0600`: written to a temp file created
/// `0600` in the same directory, synced, then renamed, so the file is never
/// readable by others or seen half-written.
pub fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    let tmp = temp_path(path);
    let res = (|| {
        let mut f = private_options().write(true).create_new(true).open(&tmp)?;
        f.write_all(contents)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Clear every permission bit of `path` outside `mode` (Unix; no-op elsewhere).
pub fn restrict(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let cur = std::fs::metadata(path)?.permissions().mode() & 0o777;
        if cur & !mode != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(cur & mode))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path) -> io::Result<u32> {
        Ok(std::fs::metadata(p)?.permissions().mode() & 0o777)
    }

    #[test]
    fn private_files_and_dirs() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("home");
        private_dir(&dir)?;
        assert_eq!(mode(&dir)?, 0o700);

        let f = dir.join("token");
        std::fs::write(&f, "old")?;
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644))?;
        write_private(&f, b"new")?;
        assert_eq!(std::fs::read_to_string(&f)?, "new");
        assert_eq!(mode(&f)?, 0o600);
        assert_eq!(std::fs::read_dir(&dir)?.count(), 1, "no temp file left");

        let g = dir.join("log");
        private_options().create(true).append(true).open(&g)?;
        assert_eq!(mode(&g)?, 0o600);

        let t = temp_path(&f);
        assert_eq!(t.parent(), f.parent());
        assert!(
            t.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".paseo-tmp-"))
        );
        Ok(())
    }

    #[test]
    fn long_file_names_write() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let f = tmp.path().join("a".repeat(250));
        write_private(&f, b"x")?;
        write_private(&f, b"y")?;
        assert_eq!(std::fs::read_to_string(&f)?, "y");
        assert_eq!(
            std::fs::read_dir(tmp.path())?.count(),
            1,
            "no temp file left"
        );
        Ok(())
    }
}
