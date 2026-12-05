//! Git through the `git` CLI, for the jobs jj has no equivalent for (clone with
//! progress, bundles). Hooks and credential helpers behave as in the CLI.

use std::path::Path;
use std::process::Output;
use std::time::Duration;

use paseo_core::{ApiError, ApiResult};
use paseo_protocol::code;
use serde_json::json;

// The lanes and the spawn rate limit live in paseo-jj, so git and jj share
// one cap on processes.
#[cfg(test)]
pub(crate) use paseo_jj::runner::LANE_SLOTS;
pub use paseo_jj::runner::Lane;

const LOCAL_TIMEOUT: Duration = Duration::from_secs(60);
/// Network operations (clone, push, pull, fetch) get longer.
pub const NETWORK_TIMEOUT: Duration = Duration::from_secs(300);

pub struct Git<'a> {
    cwd: &'a Path,
    timeout: Duration,
    ok_codes: &'a [i32],
    lane: Lane,
    /// Extra environment, e.g. `GIT_INDEX_FILE` for a temporary index.
    env: Vec<(&'static str, std::ffi::OsString)>,
}

pub fn git(cwd: &Path) -> Git<'_> {
    Git {
        cwd,
        timeout: LOCAL_TIMEOUT,
        ok_codes: &[0],
        lane: Lane::Normal,
        env: Vec::new(),
    }
}

impl<'a> Git<'a> {
    /// A command that talks to a remote: longer timeout, the network lane.
    pub fn network(mut self) -> Self {
        self.timeout = NETWORK_TIMEOUT;
        self.lane = Lane::Network;
        self
    }

    pub fn lane(mut self, lane: Lane) -> Self {
        self.lane = lane;
        self
    }

    pub fn env(mut self, key: &'static str, value: impl Into<std::ffi::OsString>) -> Self {
        self.env.push((key, value.into()));
        self
    }

    pub fn ok_codes(mut self, codes: &'a [i32]) -> Self {
        self.ok_codes = codes;
        self
    }

    pub async fn output<S: AsRef<str>>(&self, args: &[S]) -> ApiResult<Output> {
        let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
        let _slot = self.lane.permit().await?;
        let mut cmd = command(self.cwd, &args);
        cmd.envs(self.env.iter().map(|(k, v)| (k, v)));
        cmd.kill_on_drop(true);
        let out = tokio::time::timeout(self.timeout, cmd.output())
            .await
            .map_err(|_| git_error(&args, None, "timed out"))?
            .map_err(|e| ApiError::unavailable(format!("cannot run git: {e}")))?;
        let status = out.status.code();
        if status.is_some_and(|c| self.ok_codes.contains(&c)) {
            Ok(out)
        } else {
            Err(git_error(
                &args,
                status,
                String::from_utf8_lossy(&out.stderr).trim(),
            ))
        }
    }

    pub async fn run<S: AsRef<str>>(&self, args: &[S]) -> ApiResult<String> {
        let out = self.output(args).await?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// A `git` command with the daemon's environment; stdin closed.
pub fn command(cwd: &Path, args: &[&str]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        // Never block on a credential prompt; there is no terminal.
        .env("GIT_TERMINAL_PROMPT", "0")
        // Status and diff would otherwise refresh the index, which the
        // status watcher sees as a change and recomputes forever.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null());
    cmd
}

pub fn git_error(args: &[&str], exit: Option<i32>, stderr: &str) -> ApiError {
    let sub = args.first().copied().unwrap_or("git");
    // Clone and remote URLs may carry `user:token@`; errors get logged and forwarded.
    let args: Vec<String> = args.iter().map(|a| redact(a)).collect();
    let stderr = redact(stderr);
    let stderr = stderr.as_str();
    let msg = if stderr.is_empty() {
        format!("git {sub} failed")
    } else {
        format!("git {sub}: {stderr}")
    };
    ApiError::new(code::CONFLICT, msg)
        .with_data(json!({ "args": args, "exit": exit, "stderr": stderr }))
}

pub use paseo_jj::runner::redact;
