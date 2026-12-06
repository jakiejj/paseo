//! Running the GitHub CLI. Everything goes through [`GhRunner`] so tests swap
//! in recorded output and never touch the network.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use paseo_core::{ApiError, ApiResult};

/// One finished `gh` run.
#[derive(Debug, Clone, Default)]
pub struct GhOutput {
    /// Exit code; `None` when killed by a signal.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl GhOutput {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            code: Some(0),
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    pub fn fail(code: i32, stderr: impl Into<String>) -> Self {
        Self {
            code: Some(code),
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }

    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Runs `gh <args>` in `cwd`. `Err` only when gh could not run at all (not
/// installed, timed out); a non-zero exit is an `Ok` with its code.
#[async_trait]
pub trait GhRunner: Send + Sync {
    async fn run(&self, cwd: &Path, args: &[String]) -> ApiResult<GhOutput>;
}

/// The real `gh` on `PATH`.
pub struct SystemGh {
    pub program: PathBuf,
    pub timeout: Duration,
}

impl SystemGh {
    pub fn new(timeout: Duration) -> Self {
        Self {
            program: PathBuf::from("gh"),
            timeout,
        }
    }
}

#[async_trait]
impl GhRunner for SystemGh {
    async fn run(&self, cwd: &Path, args: &[String]) -> ApiResult<GhOutput> {
        let mut cmd = tokio::process::Command::new(&self.program);
        cmd.args(args)
            .current_dir(cwd)
            // Never wait on a prompt, a pager or an update check.
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("GH_SPINNER_DISABLED", "1")
            .env("GH_PAGER", "cat")
            .env("NO_COLOR", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let out = tokio::time::timeout(self.timeout, cmd.output())
            .await
            .map_err(|_| {
                ApiError::unavailable(format!(
                    "gh {} timed out after {}s",
                    args.first().map(String::as_str).unwrap_or(""),
                    self.timeout.as_secs()
                ))
            })?
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    ApiError::unavailable("gh (GitHub CLI) is not installed on this host")
                } else {
                    ApiError::unavailable(format!("cannot run gh: {e}"))
                }
            })?;
        Ok(GhOutput {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// What a failed gh run means.
#[derive(Debug, PartialEq, Eq)]
pub enum GhFailure {
    /// The branch has no pull request (or HEAD is detached).
    NoPullRequest,
    NotAuthenticated,
    /// The repository has no GitHub remote.
    NotGitHub,
    AlreadyExists,
    Other,
}

/// Not-GitHub is checked before not-authenticated: gh's not-GitHub message
/// also tells you to run `gh auth login` (to add a host).
pub fn classify(stderr: &str) -> GhFailure {
    let s = stderr.to_ascii_lowercase();
    if s.contains("no pull requests found")
        || s.contains("could not determine current branch")
        || s.contains("not on any branch")
    {
        GhFailure::NoPullRequest
    } else if s.contains("none of the git remotes")
        || s.contains("no git remotes")
        || s.contains("not a git repository")
        || s.contains("unable to determine base repository")
    {
        GhFailure::NotGitHub
    } else if s.contains("gh auth login")
        || s.contains("not logged in")
        || s.contains("authentication required")
        || s.contains("http 401")
        || s.contains("bad credentials")
    {
        GhFailure::NotAuthenticated
    } else if s.contains("already exists") {
        GhFailure::AlreadyExists
    } else {
        GhFailure::Other
    }
}

/// The API error for a failed run of `gh <what>`.
pub fn error(what: &str, out: &GhOutput) -> ApiError {
    let msg = out.stderr.trim();
    let msg = if msg.is_empty() {
        out.stdout.trim()
    } else {
        msg
    };
    let msg: String = msg.chars().take(500).collect();
    match classify(&msg) {
        GhFailure::NotAuthenticated => ApiError::unavailable(format!(
            "gh is not authenticated (run `gh auth login`): {msg}"
        )),
        GhFailure::NotGitHub => ApiError::unsupported(format!("not a GitHub repository: {msg}")),
        GhFailure::AlreadyExists => ApiError::conflict(format!("gh {what}: {msg}")),
        GhFailure::NoPullRequest => ApiError::not_found(format!("gh {what}: {msg}")),
        GhFailure::Other => ApiError::unavailable(format!("gh {what} failed: {msg}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_gh_errors() {
        assert_eq!(
            classify("no pull requests found for branch \"feat/x\"\n"),
            GhFailure::NoPullRequest
        );
        assert_eq!(
            classify("To get started with GitHub CLI, please run:  gh auth login"),
            GhFailure::NotAuthenticated
        );
        assert_eq!(
            classify(
                "none of the git remotes configured for this repository point to a known GitHub host. To tell gh about a new GitHub host, please use `gh auth login`"
            ),
            GhFailure::NotGitHub
        );
        assert_eq!(
            classify(
                "a pull request for branch \"x\" into branch \"main\" already exists:\nhttps://github.com/o/r/pull/1"
            ),
            GhFailure::AlreadyExists
        );
        assert_eq!(classify("HTTP 502: Bad Gateway"), GhFailure::Other);
    }

    #[tokio::test]
    async fn missing_binary_is_unavailable() {
        let gh = SystemGh {
            program: PathBuf::from("/nonexistent/gh-for-paseo-tests"),
            timeout: Duration::from_secs(5),
        };
        let err = gh.run(Path::new("/"), &["--version".into()]).await.err();
        assert_eq!(
            err.map(|e| e.code).as_deref(),
            Some(paseo_protocol::code::UNAVAILABLE)
        );
    }
}
