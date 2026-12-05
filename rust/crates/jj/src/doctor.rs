//! `jj.doctor`: what the host has for jj, git and workspace roots.

use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::version::{JJ_INSTALL_HINT, MIN_GIT_COLOCATED_WORKSPACES, MIN_JJ, Tools};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Doctor {
    pub jj: JjReport,
    pub git: GitReport,
    pub worktree_roots: Vec<RootReport>,
    /// One line per problem, for the app to show as is.
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JjReport {
    /// Absent when jj is not on the daemon's `PATH`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub minimum: String,
    pub supported: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// git is new enough for colocated secondary workspaces (2.42).
    pub colocated_workspaces: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RootReport {
    pub path: String,
    /// The filesystem's device id; absent when the path is missing or on
    /// Windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<u64>,
    /// How new workspaces under this root are populated (`clonefile`,
    /// `ficlone`, `refs`, `checkout`); absent until it has been probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
}

/// Report on `tools` and the given worktree roots.
pub fn doctor(tools: &Tools, worktree_roots: &[PathBuf]) -> Doctor {
    let mut warnings = vec![];
    let jj = JjReport {
        path: tools.jj.as_ref().map(|f| f.path.display().to_string()),
        version: tools
            .jj
            .as_ref()
            .and_then(|f| f.version)
            .map(|v| v.to_string()),
        minimum: MIN_JJ.to_string(),
        supported: tools.jj_supported(),
    };
    if !jj.supported {
        let what = match (&jj.path, &jj.version) {
            (None, _) => "jj is not installed.".to_string(),
            (Some(p), Some(v)) => format!("jj {v} at {p} is older than {MIN_JJ}."),
            (Some(p), None) => format!("jj at {p} did not report a version."),
        };
        warnings.push(format!("{what} {JJ_INSTALL_HINT}"));
    }
    let git = GitReport {
        path: tools.git.as_ref().map(|f| f.path.display().to_string()),
        version: tools
            .git
            .as_ref()
            .and_then(|f| f.version)
            .map(|v| v.to_string()),
        colocated_workspaces: tools.colocated_workspaces(),
    };
    match &git.path {
        None => warnings.push("git is not installed; cloning and moving workspaces need it.".into()),
        Some(_) if !git.colocated_workspaces => warnings.push(format!(
            "git {} is older than {MIN_GIT_COLOCATED_WORKSPACES}: new workspaces are not colocated, so tools that read .gitignore, gh and git rev-parse don't work in them.",
            git.version.as_deref().unwrap_or("of unknown version"),
        )),
        Some(_) => {}
    }
    Doctor {
        jj,
        git,
        worktree_roots: worktree_roots.iter().map(|r| root_report(r)).collect(),
        warnings,
    }
}

fn root_report(path: &Path) -> RootReport {
    RootReport {
        path: path.display().to_string(),
        device: device(path),
        method: None,
        free_bytes: free_bytes(path),
    }
}

#[cfg(unix)]
fn device(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.dev())
}

#[cfg(not(unix))]
fn device(_: &Path) -> Option<u64> {
    None
}

#[cfg(unix)]
fn free_bytes(path: &Path) -> Option<u64> {
    let s = rustix::fs::statvfs(path).ok()?;
    Some(s.f_bavail.saturating_mul(s.f_frsize))
}

#[cfg(not(unix))]
fn free_bytes(_: &Path) -> Option<u64> {
    None
}
