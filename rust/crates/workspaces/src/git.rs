//! Git through the `git` CLI (spec §3: behavior must match the CLI, hooks and
//! credential helpers included), plus the porcelain parsers.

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

/// True when `dir` is inside a git work tree.
pub async fn is_repo(dir: &Path) -> bool {
    git(dir)
        .run(&["rev-parse", "--is-inside-work-tree"])
        .await
        .is_ok_and(|s| s.trim() == "true")
}

/// Current branch, `None` when detached or not a repo.
pub async fn current_branch(dir: &Path) -> Option<String> {
    let s = git(dir)
        .ok_codes(&[0, 1])
        .run(&["symbolic-ref", "--short", "-q", "HEAD"])
        .await
        .ok()?;
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

pub async fn branch_exists(dir: &Path, branch: &str) -> bool {
    git(dir)
        .run(&[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .await
        .is_ok()
}

/// The remote-tracking ref (`origin/foo`) for a branch that exists on a
/// remote. `origin` wins over other remotes; otherwise the first remote that
/// has it, in `git remote` order.
pub async fn remote_branch(dir: &Path, branch: &str) -> Option<String> {
    let remotes = git(dir).run(&["remote"]).await.ok()?;
    let mut remotes: Vec<&str> = remotes
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .collect();
    remotes.sort_by_key(|r| *r != "origin");
    for r in remotes {
        let ok = git(dir)
            .run(&[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/remotes/{r}/{branch}"),
            ])
            .await
            .is_ok();
        if ok {
            return Some(format!("{r}/{branch}"));
        }
    }
    None
}

// ---------------------------------------------------------------- branches

// ---------------------------------------------------------------- log

// ---------------------------------------------------------------- stash

// ---------------------------------------------------------------- worktrees

/// One record of `git worktree list --porcelain`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorktreeEntry {
    pub path: String,
    pub head: Option<String>,
    /// Without `refs/heads/`; `None` when detached or bare.
    pub branch: Option<String>,
    pub bare: bool,
    /// The directory is gone; `git worktree prune` drops the record. Its
    /// branch still counts as checked out until then.
    pub prunable: bool,
}

impl WorktreeEntry {
    /// A checkout you can work in: not bare, not pruned away.
    pub fn usable(&self) -> bool {
        !self.bare && !self.prunable
    }
}

/// Every worktree of the repository at `dir`, main first. Uses `-z` (git
/// 2.36+) so paths may hold newlines; older git falls back to lines.
pub async fn worktrees(dir: &Path) -> ApiResult<Vec<WorktreeEntry>> {
    let g = git(dir);
    match g.run(&["worktree", "list", "--porcelain", "-z"]).await {
        Ok(out) => Ok(parse_worktree_list(&out, true)),
        Err(_) => Ok(parse_worktree_list(
            &g.run(&["worktree", "list", "--porcelain"]).await?,
            false,
        )),
    }
}

/// The main worktree of the repository whose linked worktree is `top` (a
/// canonical top level), `None` when `top` is the main one or the main is
/// bare or gone. TS groups a repository's worktrees under its main checkout.
pub async fn main_worktree_of(top: &Path) -> Option<std::path::PathBuf> {
    let first = worktrees(top).await.ok()?.into_iter().next()?;
    if !first.usable() {
        return None;
    }
    let main = tokio::fs::canonicalize(&first.path).await.ok()?;
    (main != top).then_some(main)
}

/// Parse `git worktree list --porcelain`, NUL-separated when `z`. Paseo's
/// `parseWorktreeEntriesTokens`: paths are kept byte for byte (no trimming),
/// `locked` and `detached` lines are ignored, records without a path dropped.
pub fn parse_worktree_list(out: &str, z: bool) -> Vec<WorktreeEntry> {
    let mut entries = vec![];
    let mut current: Option<WorktreeEntry> = None;
    let flush = |entries: &mut Vec<WorktreeEntry>, c: Option<WorktreeEntry>| {
        if let Some(c) = c.filter(|c| !c.path.is_empty()) {
            entries.push(c);
        }
    };
    for raw in out.split(if z { '\0' } else { '\n' }) {
        let token = if z {
            raw
        } else {
            raw.strip_suffix('\r').unwrap_or(raw)
        };
        if let Some(path) = token.strip_prefix("worktree ") {
            flush(&mut entries, current.take());
            current = Some(WorktreeEntry {
                path: path.to_string(),
                ..WorktreeEntry::default()
            });
            continue;
        }
        let Some(c) = current.as_mut() else { continue };
        if let Some(r) = token.strip_prefix("branch ") {
            let r = js_trim(r);
            c.branch = Some(r.strip_prefix("refs/heads/").unwrap_or(r).to_string());
        } else if let Some(h) = token.strip_prefix("HEAD ") {
            c.head = Some(js_trim(h).to_string());
        } else if token == "bare" {
            c.bare = true;
        } else if token.starts_with("prunable") {
            c.prunable = true;
        } else if (if z { token } else { js_trim(token) }).is_empty() {
            flush(&mut entries, current.take());
        }
    }
    flush(&mut entries, current);
    entries
}

// ---------------------------------------------------------------- ahead/behind

/// JavaScript's `\s`: Unicode `White_Space` without U+0085, plus the BOM.
/// The ports trim exactly what Paseo trims.
fn js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(js_space)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worktree_json(w: &WorktreeEntry) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("path".into(), json!(w.path));
        if let Some(h) = &w.head {
            m.insert("head".into(), json!(h));
        }
        if let Some(b) = &w.branch {
            m.insert("branchName".into(), json!(b));
        }
        if !w.usable() {
            m.insert("unusable".into(), json!(true));
        }
        if w.bare {
            m.insert("isBare".into(), json!(true));
        }
        serde_json::Value::Object(m)
    }

    /// Paseo's own results, recorded by rust-anything from the TS parsers
    /// (`worktree.ts` `parseWorktreeEntriesTokens`), including real git output with a
    /// prunable, a detached, a bare and a space-suffixed worktree.
    #[test]
    fn matches_recorded_paseo_parsers() {
        let cases = include_str!("../tests/data/git_parse_cases.jsonl");
        let mut counts = std::collections::BTreeMap::<String, usize>::new();
        for line in cases.lines().filter(|l| !l.is_empty()) {
            let case: serde_json::Value = serde_json::from_str(line).expect("case json");
            let f = case["fn"].as_str().unwrap_or_default();
            let args = &case["args"];
            let text = args[0].as_str().unwrap_or_default();
            // `-0` is recorded as `{"$num":"-0"}`; it is 0 here.
            let want: serde_json::Value =
                serde_json::from_str(&case["ok"].to_string().replace(r#"{"$num":"-0"}"#, "0"))
                    .expect("ok json");
            let got = match f {
                "parseWorktreeEntries" => {
                    let line_mode = args[1].as_bool().unwrap_or(false);
                    json!(
                        parse_worktree_list(text, !line_mode)
                            .iter()
                            .map(worktree_json)
                            .collect::<Vec<_>>()
                    )
                }
                other => panic!("unknown fn {other}"),
            };
            assert_eq!(got, want, "{f}({args})");
            *counts.entry(f.to_string()).or_default() += 1;
        }
        assert_eq!(counts["parseWorktreeEntries"], 133);
    }

    #[test]
    fn worktree_paths_keep_newlines_and_spaces_with_z() {
        let out = "worktree /r\0HEAD a\0branch refs/heads/main\0\0\
                   worktree /w 3\nx \0HEAD a\0detached\0\0\
                   worktree /l\0HEAD a\0branch refs/heads/l\0locked why\nnot\0\0";
        let w = parse_worktree_list(out, true);
        assert_eq!(w.len(), 3);
        assert_eq!(w[1].path, "/w 3\nx ");
        assert_eq!(w[1].branch, None);
        assert!(w[1].usable());
        assert_eq!(w[2].branch.as_deref(), Some("l"));
        assert!(w[2].usable(), "locked is still usable");
    }
}
