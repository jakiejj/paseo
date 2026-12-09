//! Finding jj and git, and the jj version gate.
//!
//! The daemon resolves both at start from `PATH` (minus every Paseo shim
//! directory, [`is_shim_dir`]) and checks jj against [`MIN_JJ`]. A missing or too-old jj
//! leaves the daemon running; anything that needs jj gets
//! `failed_precondition` with the install hint, and `jj.doctor` reports it.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use paseo_protocol::ApiError;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::runner::{ApiResult, Jj};

/// A `major.minor.patch` tool version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// The first `x.y[.z]` in `s`, ignoring anything after it
    /// (`0.48.0-7c41378f`, `2.39.5.windows.1`).
    pub fn find(s: &str) -> Option<Version> {
        s.split(|c: char| c.is_whitespace())
            .find_map(|word| Self::parse_leading(word.trim_start_matches('v')))
    }

    fn parse_leading(word: &str) -> Option<Version> {
        let end = word
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(word.len());
        let mut parts = word[..end].split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        Some(Version::new(major, minor, patch))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// The oldest jj Paseo runs on: 0.48 has the operation's `workspace_name`,
/// recorded workspace roots and colocated secondary workspaces.
pub const MIN_JJ: Version = Version::new(0, 48, 0);

/// Colocated secondary workspaces (`jj workspace add --colocate`) need
/// `git worktree add --orphan`, new in git 2.42.
pub const MIN_GIT_COLOCATED_WORKSPACES: Version = Version::new(2, 42, 0);

pub const JJ_INSTALL_HINT: &str = "Install jj 0.48 or later and make sure it is on the daemon's PATH: https://jj-vcs.github.io/jj/latest/install-and-setup/";

/// One tool as found on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub path: PathBuf,
    /// `None` when `--version` failed or printed no version.
    pub version: Option<Version>,
}

/// jj and git as the daemon found them at start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tools {
    pub jj: Option<Found>,
    pub git: Option<Found>,
}

impl Tools {
    /// Look up `jj` and `git` on `path_var` (the daemon's `PATH`), skipping
    /// `exclude` (the agent shim directory), and ask each for its version.
    pub async fn detect(path_var: Option<&std::ffi::OsStr>, exclude: Option<&Path>) -> Tools {
        let (jj, git) = tokio::join!(
            found("jj", path_var, exclude),
            found("git", path_var, exclude)
        );
        Tools { jj, git }
    }

    /// The daemon's own `PATH`.
    pub async fn detect_from_env(exclude: Option<&Path>) -> Tools {
        let path = std::env::var_os("PATH");
        Self::detect(path.as_deref(), exclude).await
    }

    pub fn jj_supported(&self) -> bool {
        self.jj
            .as_ref()
            .and_then(|f| f.version)
            .is_some_and(|v| v >= MIN_JJ)
    }

    pub fn colocated_workspaces(&self) -> bool {
        self.git
            .as_ref()
            .and_then(|f| f.version)
            .is_some_and(|v| v >= MIN_GIT_COLOCATED_WORKSPACES)
    }

    /// The version gate: a [`Jj`] to run commands with, or
    /// `failed_precondition` naming what was found and the install hint.
    pub fn jj(&self) -> ApiResult<Jj> {
        let git = self.git.as_ref().map(|g| g.path.clone());
        match &self.jj {
            Some(Found {
                path,
                version: Some(v),
            }) if *v >= MIN_JJ => Ok(Jj::new(path.clone(), git)),
            Some(Found { path, version }) => {
                let found =
                    version.map_or_else(|| "an unknown version".to_string(), |v| v.to_string());
                Err(ApiError::failed_precondition(format!(
                    "jj {found} at {} is too old; Paseo needs {MIN_JJ} or later",
                    path.display()
                ))
                .with_data(json!({
                    "jj": { "path": path, "version": version.map(|v| v.to_string()) },
                    "minimum": MIN_JJ.to_string(),
                    "hint": JJ_INSTALL_HINT,
                })))
            }
            None => Err(
                ApiError::failed_precondition("jj is not installed").with_data(json!({
                    "jj": null,
                    "minimum": MIN_JJ.to_string(),
                    "hint": JJ_INSTALL_HINT,
                })),
            ),
        }
    }
}

async fn found(
    name: &str,
    path_var: Option<&std::ffi::OsStr>,
    exclude: Option<&Path>,
) -> Option<Found> {
    let path = which(name, path_var?, exclude)?;
    let version = version_of(&path).await;
    Some(Found { path, version })
}

/// `<bin> --version`, parsed; `None` if it fails or prints no version.
pub async fn version_of(bin: &Path) -> Option<Version> {
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(bin)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    Version::find(&String::from_utf8_lossy(&out.stdout))
}

/// The first executable `name` in the `PATH`-style list `path_var`, skipping
/// the directory `exclude` and every Paseo shim directory ([`is_shim_dir`]).
pub fn which(name: &str, path_var: &std::ffi::OsStr, exclude: Option<&Path>) -> Option<PathBuf> {
    let exclude = exclude.map(|e| e.canonicalize().unwrap_or_else(|_| e.to_path_buf()));
    std::env::split_paths(path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .filter(|dir| {
            let Some(ex) = &exclude else { return true };
            let dir = dir.canonicalize().unwrap_or_else(|_| dir.clone());
            &dir != ex
        })
        .filter(|dir| !is_shim_dir(dir))
        .flat_map(|dir| candidates(name).into_iter().map(move |n| dir.join(n)))
        .find(|p| is_executable(p))
}

/// A Paseo shim directory, this home's or any other's: its `jj` and `git`
/// are links to one binary, which real jj and git never are. The daemon must
/// not run jj through a shim: the shim waits for the working-copy lock the
/// daemon holds while it runs jj, and the git shim refuses writes. A shim
/// directory reaches the daemon's `PATH` when it starts from an agent's
/// shell (`daemon run`, a preflight or dev daemon, or `daemon install`,
/// which writes that `PATH` into the service).
pub fn is_shim_dir(dir: &Path) -> bool {
    let target = |name: &str| {
        candidates(name)
            .into_iter()
            .map(|n| dir.join(n))
            .find(|p| is_executable(p))
            .and_then(|p| p.canonicalize().ok())
    };
    matches!((target("jj"), target("git")), (Some(jj), Some(git)) if jj == git)
}

fn candidates(name: &str) -> Vec<String> {
    if cfg!(windows) {
        vec![
            format!("{name}.exe"),
            format!("{name}.cmd"),
            name.to_string(),
        ]
    } else {
        vec![name.to_string()]
    }
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_versions_in_tool_output() {
        let v = |s: &str| Version::find(s);
        assert_eq!(
            v("jj 0.48.0-7c41378fabc3603d72c4b77fc3ab77cc0aab1412"),
            Some(Version::new(0, 48, 0))
        );
        assert_eq!(v("jj 0.48.0\n"), Some(Version::new(0, 48, 0)));
        assert_eq!(v("jj 0.49.1-nightly"), Some(Version::new(0, 49, 1)));
        assert_eq!(v("git version 2.39.5"), Some(Version::new(2, 39, 5)));
        assert_eq!(
            v("git version 2.47.1.windows.2"),
            Some(Version::new(2, 47, 1))
        );
        assert_eq!(
            v("git version 2.39.5 (Apple Git-154)"),
            Some(Version::new(2, 39, 5))
        );
        assert_eq!(v("jj 1.2"), Some(Version::new(1, 2, 0)));
        assert_eq!(v("jj nightly"), None);
        assert_eq!(v(""), None);
    }

    /// Another home's shims ahead of the real jj and git on `PATH` are
    /// skipped; a tool that is merely a link (Homebrew's) is not.
    #[cfg(unix)]
    #[test]
    fn which_skips_any_paseo_shim_directory() -> std::io::Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir()?;
        let dir = |name: &str| -> std::io::Result<PathBuf> {
            let d = root.path().join(name);
            std::fs::create_dir_all(&d)?;
            Ok(d)
        };
        let exe = |path: &Path| -> std::io::Result<()> {
            std::fs::write(path, "#!/bin/sh\n")?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        };
        let paseo = root.path().join("paseo");
        exe(&paseo)?;
        let shims = dir("other-home/shims")?;
        symlink(&paseo, shims.join("jj"))?;
        symlink(&paseo, shims.join("git"))?;
        let cellar = dir("Cellar/jj/bin")?;
        exe(&cellar.join("jj"))?;
        let bin = dir("bin")?;
        symlink(cellar.join("jj"), bin.join("jj"))?;
        exe(&bin.join("git"))?;
        let path = std::env::join_paths([&shims, &bin]).map_err(std::io::Error::other)?;

        assert!(is_shim_dir(&shims));
        assert!(!is_shim_dir(&bin));
        assert_eq!(which("jj", &path, None), Some(bin.join("jj")));
        assert_eq!(which("git", &path, None), Some(bin.join("git")));
        // Only shims: nothing.
        assert_eq!(which("jj", shims.as_os_str(), None), None);
        Ok(())
    }

    #[test]
    fn versions_order_numerically() {
        assert!(Version::new(0, 48, 0) >= MIN_JJ);
        assert!(Version::new(0, 100, 0) > Version::new(0, 48, 9));
        assert!(Version::new(0, 47, 99) < MIN_JJ);
        assert!(Version::new(1, 0, 0) > MIN_JJ);
    }
}
