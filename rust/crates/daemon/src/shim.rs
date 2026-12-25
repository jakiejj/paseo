//! The `jj` and `git` shims agents get first on their `PATH` (docs/jj.md,
//! "Shims"). Both are links to this binary, which dispatches on `argv[0]`
//! before anything else starts.
//!
//! - `jj` takes the working-copy lock (`.jj/paseo.lock`), refuses the
//!   commands Paseo owns, and in a shared working copy commands that discard or
//!   consume everyone’s edits. A `jj git push` that would move a protected
//!   bookmark backward or sideways is refused (`paseo_jj::push_guard`), and
//!   `jj workspace update-stale` keeps unrecorded edits (`paseo_jj::stale`).
//!   Then it becomes the real jj (`exec`), with the
//!   agent as `operation.username` and the real git as
//!   `git.executable-path`, still holding the lock.
//! - `git` runs read-only commands with the real git and refuses the rest
//!   with the jj equivalent, inside jj workspaces only.
//!
//! The shims are guidance, not a sandbox: an agent can run `/usr/bin/git`.

mod team;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use paseo_jj::agents::{
    AGENTS_FILE, ENV_AGENT, ENV_GIT, ENV_JJ, SHIM_DIR, is_shared, workspace_root,
};
use paseo_jj::{WcLock, push_guard, stale};

/// How long a jj command waits for the working-copy lock before giving up.
const LOCK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// When it says that it is waiting.
const LOCK_NOTICE: Duration = Duration::from_secs(2);

/// Run as a shim when invoked as `jj` or `git`; `None` for anything else.
/// Returns the exit code (an `exec` that works never returns).
pub fn dispatch() -> Option<i32> {
    let mut args = std::env::args_os();
    let argv0 = PathBuf::from(args.next()?);
    let name = argv0.file_stem()?.to_str()?.to_ascii_lowercase();
    let args: Vec<OsString> = args.collect();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match name.as_str() {
        "jj" => Some(jj_main(&args, &cwd)),
        "git" => Some(git_main(&args, &cwd)),
        _ => None,
    }
}

/// Link `jj` and `git` in `<home>/shims` to `exe` (the daemon binary). Run
/// at every daemon start, so the links follow the binary.
pub fn install(home: &Path, exe: &Path) -> std::io::Result<PathBuf> {
    let dir = home.join(SHIM_DIR);
    std::fs::create_dir_all(&dir)?;
    for name in ["jj", "git"] {
        let file = if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_string()
        };
        let dest = dir.join(&file);
        let tmp = dir.join(format!(".{file}.{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        #[cfg(unix)]
        std::os::unix::fs::symlink(exe, &tmp)?;
        // Windows symlinks need a privilege; a hard link (same volume) or a
        // copy does the job, since dispatch reads argv[0], not the target.
        #[cfg(not(unix))]
        if std::fs::hard_link(exe, &tmp).is_err() {
            std::fs::copy(exe, &tmp)?;
        }
        std::fs::rename(&tmp, &dest)?;
    }
    Ok(dir)
}

// ------------------------------------------------------------------ jj

fn jj_main(args: &[OsString], cwd: &Path) -> i32 {
    let Some(real) = real_tool("jj", ENV_JJ) else {
        eprintln!("paseo jj shim: no real jj found on PATH");
        return 127;
    };
    let strs = lossy(args);
    let agent = std::env::var(ENV_AGENT).ok().filter(|a| !a.is_empty());
    if strs.first().is_some_and(|s| s == "team") {
        let (Some(root), Some(agent)) = (workspace_root(cwd), agent.as_deref()) else {
            eprintln!("jj team requires a Paseo agent in a jj checkout");
            return 1;
        };
        return match team::run(&root, cwd, &real, agent, &strs[1..]) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("jj team: {e:#}");
                1
            }
        };
    }
    // The push guard's override is the shim's, not jj's: take it out of the args.
    let is_push = {
        let p = JjArgs::parse(&strs);
        p.command() == Some("git") && p.sub() == Some("push") && !p.is_help()
    };
    let allow_rewrite = is_push && strs.iter().any(|a| a == push_guard::OVERRIDE_FLAG);
    let (args, strs): (Vec<OsString>, Vec<String>) = if is_push {
        args.iter()
            .zip(strs)
            .filter(|(_, s)| s != push_guard::OVERRIDE_FLAG)
            .map(|(a, s)| (a.clone(), s))
            .unzip()
    } else {
        (args.to_vec(), strs)
    };
    let parsed = JjArgs::parse(&strs);
    let start = parsed
        .repository
        .as_deref()
        .map_or_else(|| cwd.to_path_buf(), |r| cwd.join(r));
    let root = workspace_root(&start);
    if let Some(root) = &root {
        let shared = is_shared(root);
        if let Err(msg) = jj_verdict(&parsed, shared) {
            eprintln!("{msg}");
            return 1;
        }
        if parsed.command() == Some("undo")
            && let Err(msg) = check_undo(&real, root, agent.as_deref())
        {
            eprintln!("{msg}");
            return 1;
        }
    }
    let prefix = jj_prefix(agent.as_deref(), real_tool("git", ENV_GIT).as_deref());
    let mut cmd = Command::new(&real);
    cmd.args(&prefix).args(&args);
    // Reads that skip the working copy can't race a snapshot.
    let lock = match &root {
        Some(root) if !parsed.ignore_working_copy => {
            match WcLock::acquire_blocking(root, LOCK_TIMEOUT, LOCK_NOTICE, || {
                eprintln!("Waiting for another jj command in this workspace...");
            }) {
                Ok(l) => Some(l),
                Err(e) => {
                    eprintln!("paseo jj shim: {}", e.message);
                    return 1;
                }
            }
        }
        _ => None,
    };
    if let (Some(root), Some(agent)) = (&root, agent.as_deref())
        && matches!(parsed.command(), Some("commit" | "squash" | "split"))
        && let Err(e) = team::check_paths(root, cwd, agent, parsed.rest())
    {
        eprintln!("jj team: {e:#}");
        return 1;
    }
    if let Some(root) = &root
        && parsed.command() == Some("workspace")
        && parsed.sub() == Some("update-stale")
        && !parsed.is_help()
    {
        let code = match recover_stale(&real, root, &prefix) {
            Ok(report) => {
                eprintln!("{report}");
                0
            }
            Err(msg) => {
                eprintln!("{msg}");
                1
            }
        };
        drop(lock);
        return code;
    }
    if let Some(root) = &root
        && is_push
        && !allow_rewrite
        && !parsed.has(&["--dry-run"])
        && let Err(msg) = check_push(&real, root, &prefix, &strs)
    {
        eprintln!("{msg}");
        return 1;
    }
    exec_holding(cmd, lock)
}

/// `jj workspace update-stale` without losing edits ([`stale`]): update, then
/// squash the copy of `@` that holds the edits made since the last snapshot
/// back into `@`. Runs under the working-copy lock; returns the report.
pub(crate) fn recover_stale(
    real: &Path,
    root: &Path,
    prefix: &[OsString],
) -> Result<String, String> {
    use paseo_jj::stale::Outcome;
    let jj = |args: &[&str], read: bool| -> Result<String, String> {
        let mut cmd = Command::new(real);
        cmd.current_dir(root)
            .args(prefix)
            .args(["--no-pager", "--color=never"]);
        if read {
            cmd.arg("--ignore-working-copy");
        }
        let out = cmd
            .args(args)
            .output()
            .map_err(|e| format!("paseo jj shim: {e}"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    };
    let log = |revset: &str, template: &str| {
        jj(&["log", "--no-graph", "-r", revset, "-T", template], true)
    };
    let since = stale::checkout_op(root).unwrap_or_default();
    let ops = jj(
        &[
            "op",
            "log",
            "--no-graph",
            "-n",
            stale::OP_LIMIT,
            "-T",
            stale::OP_LINES,
        ],
        true,
    )
    .unwrap_or_default();
    let change = log("@", "change_id")?;
    let copies = stale::copies_revset(change.trim());
    let before = log(&copies, stale::COMMIT_LINES)?;
    jj(&["workspace", "update-stale"], false)?;
    let current = log("@", "commit_id")?;
    let after = log(&copies, stale::COMMIT_LINES)?;
    let new = stale::new_copies(&before, &after, current.trim());
    let outcome = match new.as_slice() {
        [] => Outcome::Updated,
        [copy] => {
            let squash = stale::squash_args(copy);
            jj(
                &squash.iter().map(String::as_str).collect::<Vec<_>>(),
                false,
            )?;
            Outcome::Kept {
                conflicted: log("@", "conflict")?.trim() == "true",
            }
        }
        _ => Outcome::Ambiguous(new),
    };
    Ok(stale::report(&stale::ops_since(&ops, &since), &outcome))
}

/// Refuse a push that moves a protected bookmark backward or sideways, or
/// deletes it ([`push_guard`]). Runs under the working-copy lock, so the dry
/// run sees the snapshot the push will. A dry run that fails lets the push
/// run and report the same error itself.
fn check_push(
    real: &Path,
    root: &Path,
    prefix: &[OsString],
    push: &[String],
) -> Result<(), String> {
    let trunk = Command::new(real)
        .arg("-R")
        .arg(root)
        .args([
            "--no-pager",
            "--color=never",
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "trunk()",
            "-T",
            push_guard::TRUNK_NAMES,
        ])
        .output()
        .map_err(|e| format!("paseo jj shim: {e}"))?;
    let protected = push_guard::protected(root, &String::from_utf8_lossy(&trunk.stdout));
    if protected.is_empty() {
        return Ok(());
    }
    let dry = Command::new(real)
        .args(prefix)
        .arg("--no-pager")
        .args(push_guard::dry_run_args(push))
        .output()
        .map_err(|e| format!("paseo jj shim: {e}"))?;
    if !dry.status.success() {
        return Ok(());
    }
    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&dry.stderr),
        String::from_utf8_lossy(&dry.stdout)
    );
    let moves = push_guard::lossy_moves(&report, &protected);
    if moves.is_empty() {
        Ok(())
    } else {
        Err(push_guard::refusal(&moves))
    }
}

/// `--config` options the shim puts ahead of the agent's own.
pub fn jj_prefix(agent: Option<&str>, git: Option<&Path>) -> Vec<OsString> {
    let mut out = Vec::new();
    if let Some(a) = agent {
        out.push("--config".into());
        out.push(format!("operation.username={a}").into());
    }
    // jj's own fetch and push would otherwise find the git shim on PATH.
    if let Some(g) = git {
        out.push("--config".into());
        let mut kv = OsString::from("git.executable-path=");
        kv.push(toml_string(g));
        out.push(kv);
    }
    out
}

/// A path as a TOML string, so backslashes on Windows survive jj's parse.
fn toml_string(p: &Path) -> String {
    let s = p.to_string_lossy();
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `jj undo` only undoes this agent's own newest operation.
fn check_undo(real: &Path, root: &Path, agent: Option<&str>) -> Result<(), String> {
    let Some(agent) = agent else { return Ok(()) };
    let out = Command::new(real)
        .arg("-R")
        .arg(root)
        .args([
            "--no-pager",
            "--color=never",
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "--limit=1",
            "--template",
            paseo_jj::template::OPERATION,
        ])
        .output()
        .map_err(|e| format!("paseo jj shim: {e}"))?;
    let ops = paseo_jj::template::parse_operations(&String::from_utf8_lossy(&out.stdout))
        .unwrap_or_default();
    match ops.first() {
        Some(op) if op.username != agent => Err(format!(
            "Paseo refused `jj undo`: the newest operation ({}) was made by {}, not by you. \
             Ask the user instead.",
            op.description,
            if op.username.is_empty() {
                "someone else"
            } else {
                &op.username
            }
        )),
        _ => Ok(()),
    }
}

/// A jj command line, split enough to classify it. Global options can come
/// anywhere (clap globals), so options are recognised wherever they are.
#[derive(Debug, Default)]
pub struct JjArgs {
    /// Words that are neither options nor option values: the command,
    /// subcommand, then revsets or paths.
    pub positional: Vec<String>,
    /// Options as given, with their values.
    pub options: Vec<(String, Option<String>)>,
    pub repository: Option<String>,
    pub ignore_working_copy: bool,
}

/// Options that take a value, global and per command. A wrong guess only
/// matters for the commands classified below.
const JJ_VALUE_OPTS: &[&str] = &[
    "-R",
    "--repository",
    "--at-operation",
    "--at-op",
    "--color",
    "--config",
    "--config-file",
    "--config-toml",
    "-m",
    "--message",
    "-r",
    "--revision",
    "--revisions",
    "-s",
    "--source",
    "-b",
    "--branch",
    "-o",
    "--onto",
    "-d",
    "--destination",
    "-A",
    "--insert-after",
    "--after",
    "-B",
    "--insert-before",
    "--before",
    "-f",
    "--from",
    "-t",
    "--to",
    "--into",
    "--tool",
    "--author",
    "-T",
    "--template",
    "-n",
    "--limit",
    "--remote",
    "--context",
];

impl JjArgs {
    pub fn parse<S: AsRef<str>>(args: &[S]) -> JjArgs {
        let mut out = JjArgs::default();
        let mut it = args.iter().map(AsRef::as_ref);
        while let Some(a) = it.next() {
            if a == "--" {
                out.positional.extend(it.by_ref().map(String::from));
                break;
            }
            if !a.starts_with('-') || a == "-" {
                out.positional.push(a.to_string());
                continue;
            }
            let (name, value) = if let Some((n, v)) = a.split_once('=')
                && n.starts_with("--")
            {
                (n.to_string(), Some(v.to_string()))
            } else if JJ_VALUE_OPTS.contains(&a) {
                (a.to_string(), it.next().map(String::from))
            } else if !a.starts_with("--")
                && let (Some(short), Some(v)) = (a.get(..2), a.get(2..))
                && !v.is_empty()
                && JJ_VALUE_OPTS.contains(&short)
            {
                (
                    short.to_string(),
                    Some(v.trim_start_matches('=').to_string()),
                )
            } else {
                (a.to_string(), None)
            };
            match name.as_str() {
                "-R" | "--repository" => out.repository = value.clone(),
                "--ignore-working-copy" => out.ignore_working_copy = true,
                _ => {}
            }
            out.options.push((name, value));
        }
        out
    }

    /// The command, with jj's built-in aliases resolved.
    pub fn command(&self) -> Option<&str> {
        self.positional.first().map(|c| match c.as_str() {
            "ci" => "commit",
            "desc" => "describe",
            "op" => "operation",
            "st" => "status",
            "b" => "bookmark",
            other => other,
        })
    }

    fn sub(&self) -> Option<&str> {
        self.positional.get(1).map(String::as_str)
    }

    /// Everything after the command word.
    fn rest(&self) -> &[String] {
        self.positional.get(1..).unwrap_or_default()
    }

    fn values(&self, names: &[&str]) -> Vec<&str> {
        self.options
            .iter()
            .filter(|(n, _)| names.contains(&n.as_str()))
            .filter_map(|(_, v)| v.as_deref())
            .collect()
    }

    fn has(&self, names: &[&str]) -> bool {
        self.options
            .iter()
            .any(|(n, _)| names.contains(&n.as_str()))
    }

    fn is_help(&self) -> bool {
        self.has(&["-h", "--help"]) || self.command() == Some("help")
    }
}

/// Whether the shim lets `args` through in a jj workspace. `Err` is the
/// message for the agent.
pub fn jj_verdict(args: &JjArgs, shared: bool) -> Result<(), String> {
    if args.is_help() {
        return Ok(());
    }
    let Some(cmd) = args.command() else {
        return Ok(());
    };
    let owned = match (cmd, args.sub()) {
        ("operation", Some(s @ ("restore" | "abandon"))) => Some(format!("jj op {s}")),
        ("util", Some("gc")) => Some("jj util gc".into()),
        ("workspace", Some(s @ ("add" | "forget" | "rename"))) => Some(format!("jj workspace {s}")),
        ("git", Some(s @ ("init" | "clone"))) => Some(format!("jj git {s}")),
        _ => None,
    };
    if let Some(what) = owned {
        return Err(format!(
            "Paseo refused `{what}`: Paseo manages that for this workspace. Ask the user instead."
        ));
    }
    if !shared {
        return Ok(());
    }
    let at = |v: &str| v.trim() == "@";
    let takes_all = match cmd {
        // Default revision: @.
        "abandon" => {
            let revs: Vec<&str> = args
                .rest()
                .iter()
                .map(String::as_str)
                .chain(args.values(&["-r", "--revision", "--revisions"]))
                .collect();
            revs.is_empty() || revs.into_iter().any(at)
        }
        "commit" => args.rest().is_empty(),
        "squash" | "split" => {
            let src = args.values(&["-r", "--revision", "--from", "-f"]);
            let from_at = src.is_empty() || src.into_iter().any(at);
            from_at && args.rest().is_empty()
        }
        _ => false,
    };
    if takes_all {
        let reason = if cmd == "abandon" {
            "abandoning @ can discard another agent's work"
        } else {
            "name the paths you changed to preserve other agents' edits"
        };
        return Err(format!(
            "Paseo refused `jj {cmd}` in a shared working copy (.jj/{AGENTS_FILE}): {reason}."
        ));
    }
    Ok(())
}

// ------------------------------------------------------------------ git

fn git_main(args: &[OsString], cwd: &Path) -> i32 {
    let Some(real) = real_tool("git", ENV_GIT) else {
        eprintln!("paseo git shim: no real git found on PATH");
        return 127;
    };
    let strs = lossy(args);
    let parsed = GitArgs::parse(&strs);
    let start = parsed
        .dir
        .as_deref()
        .map_or_else(|| cwd.to_path_buf(), |d| cwd.join(d));
    let mut cmd = Command::new(&real);
    cmd.args(args);
    if workspace_root(&start).is_some() {
        if let Err(msg) = git_verdict(&parsed)
            && !creates_repo_outside(&parsed, &start)
        {
            eprintln!("{msg}");
            return 1;
        }
        // `git status` refreshes the index otherwise; leave jj's checkout alone.
        cmd.env("GIT_OPTIONAL_LOCKS", "0");
    }
    exec_holding(cmd, None)
}

/// A git command line: global options, the subcommand and its arguments.
#[derive(Debug, Default)]
pub struct GitArgs {
    pub dir: Option<String>,
    pub sub: Option<String>,
    pub rest: Vec<String>,
    /// Global options that can send git's writes somewhere else.
    pub redirected: bool,
}

impl GitArgs {
    pub fn parse<S: AsRef<str>>(args: &[S]) -> GitArgs {
        let mut out = GitArgs::default();
        let mut it = args.iter().map(AsRef::as_ref);
        while let Some(a) = it.next() {
            match a {
                // git applies each `-C` to the directory the last one gave.
                "-C" => {
                    if let Some(d) = it.next() {
                        let from = PathBuf::from(out.dir.take().unwrap_or_default());
                        out.dir = Some(from.join(d).to_string_lossy().into_owned());
                    }
                }
                "-c" => {
                    let key = it.next().unwrap_or_default().to_ascii_lowercase();
                    out.redirected |= !["init.", "user.", "advice."]
                        .iter()
                        .any(|p| key.starts_with(p));
                }
                "--git-dir" | "--work-tree" | "--namespace" | "--config-env" => {
                    it.next();
                    out.redirected = true;
                }
                _ if [
                    "--git-dir=",
                    "--work-tree=",
                    "--namespace=",
                    "--config-env=",
                ]
                .iter()
                .any(|p| a.starts_with(p)) =>
                {
                    out.redirected = true;
                }
                _ if a.starts_with('-') => {}
                _ => {
                    out.sub = Some(a.to_string());
                    out.rest = it.map(String::from).collect();
                    break;
                }
            }
        }
        out
    }
}

/// git subcommands that never write, in any form.
const GIT_READ_ONLY: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "blame",
    "grep",
    "rev-parse",
    "rev-list",
    "ls-files",
    "ls-tree",
    "cat-file",
    "merge-base",
    "for-each-ref",
    "show-ref",
    "describe",
    "name-rev",
    "shortlog",
    "check-ignore",
    "var",
    "version",
    "help",
];

/// Whether the git shim runs `args` in a jj workspace. `Err` is the one-line
/// refusal with the jj equivalent.
pub fn git_verdict(args: &GitArgs) -> Result<(), String> {
    let Some(sub) = args.sub.as_deref() else {
        return Ok(());
    };
    let rest: Vec<&str> = args.rest.iter().map(String::as_str).collect();
    let positional: Vec<&str> = rest
        .iter()
        .copied()
        .filter(|a| !a.starts_with('-'))
        .collect();
    let allowed = GIT_READ_ONLY.contains(&sub)
        || match sub {
            "remote" => {
                rest.is_empty()
                    || rest.iter().all(|a| matches!(*a, "-v" | "--verbose"))
                    || positional.first() == Some(&"get-url")
            }
            "config" => {
                const WRITES: &[&str] = &[
                    "--unset",
                    "--unset-all",
                    "--add",
                    "--replace-all",
                    "--rename-section",
                    "--remove-section",
                    "-e",
                    "--edit",
                ];
                let reads = rest.iter().any(|a| {
                    matches!(
                        *a,
                        "--get" | "--get-all" | "--get-regexp" | "--get-urlmatch" | "--list" | "-l"
                    )
                }) || matches!(positional.first(), Some(&("get" | "list")));
                reads || (positional.len() == 1 && !rest.iter().any(|a| WRITES.contains(a)))
            }
            "worktree" => positional.first() == Some(&"list"),
            "symbolic-ref" => {
                positional.len() <= 1 && !rest.iter().any(|a| matches!(*a, "-d" | "--delete"))
            }
            _ => false,
        };
    if allowed {
        return Ok(());
    }
    let instead = match sub {
        "commit" => "Use `jj commit -m \"<message>\" <paths>` (or `jj describe -m` for @)",
        "add" | "rm" | "mv" | "restore" => {
            "jj has no staging area: files you change are already in @. Use `jj restore <paths>` to discard"
        }
        "checkout" | "switch" => "Use `jj new <change>` to start work on top of a change",
        "reset" => "Use `jj restore` to discard changes, or `jj undo`",
        "stash" => "Use `jj new` to park work in its own change",
        "rebase" => "Use `jj rebase -o <destination>`",
        "merge" => "Use `jj new <change-a> <change-b>` to make a merge change",
        "cherry-pick" => "Use `jj duplicate <change> -o @`",
        "revert" => "Use `jj revert -r <change> -B @`",
        "pull" | "fetch" => "Use `jj git fetch`, then `jj rebase -o 'trunk()'`",
        "push" => "Use `jj git push -b <bookmark>`",
        "branch" => "Use `jj bookmark list` / `jj bookmark set <name> -r <change>`",
        "tag" => "Use `jj tag list`",
        "clean" => "Use `jj restore` to drop changes to tracked files",
        "init" | "clone" => {
            "Paseo manages repositories and workspaces. Name a folder outside them, or ask the user"
        }
        "worktree" => "Paseo manages repositories and workspaces; ask the user",
        _ => "Use the jj equivalent, or ask the user",
    };
    Err(format!(
        "Paseo refused `git {sub}` in this jj workspace. {instead}."
    ))
}

/// `git init <dir>` or `git clone <repo> <dir>` that makes a repository away from
/// every jj workspace and managed repository, as a test's temporary one is.
/// Options this does not know may name another place to write, so they fail.
fn creates_repo_outside(args: &GitArgs, start: &Path) -> bool {
    const REDIRECTS: &[&str] = &[
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_INDEX_FILE",
    ];
    if args.redirected || REDIRECTS.iter().any(|v| std::env::var_os(v).is_some()) {
        return false;
    }
    let (flags, valued, dir_at): (&[&str], &[&str], usize) = match args.sub.as_deref() {
        Some("init") => (
            &["-q", "--quiet", "--bare", "--shared", "--template="],
            &["-b", "--initial-branch", "--object-format", "--ref-format"],
            0,
        ),
        Some("clone") => (
            &[
                "-q",
                "--quiet",
                "-v",
                "--verbose",
                "--progress",
                "-n",
                "--no-checkout",
                "--bare",
                "--mirror",
                "-l",
                "--local",
                "--no-local",
                "--no-hardlinks",
                "--no-tags",
                "--single-branch",
                "--no-single-branch",
            ],
            &["-b", "--branch", "--depth", "-o", "--origin", "--filter"],
            1,
        ),
        _ => return false,
    };
    let mut positional = Vec::new();
    let mut it = args.rest.iter().map(String::as_str);
    while let Some(a) = it.next() {
        if a == "--" {
            positional.extend(it.by_ref());
        } else if !a.starts_with('-') {
            positional.push(a);
        } else if valued.contains(&a) {
            it.next();
        } else if !flags.contains(&a)
            && !a
                .split_once('=')
                .is_some_and(|(name, _)| name.starts_with("--") && valued.contains(&name))
        {
            return false;
        }
    }
    positional.len() == dir_at + 1
        && resolve_new(&start.join(positional[dir_at])).is_some_and(|dir| !is_managed(&dir))
}

/// `path` without symlinks or `..`, though its last folders may not exist yet.
/// `None` when that cannot be told.
fn resolve_new(path: &Path) -> Option<PathBuf> {
    match path.canonicalize() {
        Ok(real) => Some(real),
        // A dangling link: git would write to wherever it points.
        Err(_) if path.symlink_metadata().is_ok() => None,
        Err(_) => Some(resolve_new(path.parent()?)?.join(path.file_name()?)),
    }
}

/// In a jj workspace, or in the storage of a repository.
fn is_managed(dir: &Path) -> bool {
    workspace_root(dir).is_some()
        || dir.ancestors().any(|d| {
            d.file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case(".git") || n.eq_ignore_ascii_case(".jj"))
                || (d.join("HEAD").is_file() && d.join("objects").is_dir())
        })
}

// ------------------------------------------------------------------ common

fn lossy(args: &[OsString]) -> Vec<String> {
    args.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

/// The real tool: `$env` from the daemon, else the first `name` on `PATH`
/// that is not this binary.
fn real_tool(name: &str, env: &str) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(env).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let me = std::env::current_exe().ok()?.canonicalize().ok()?;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        let p = paseo_jj::version::which(name, dir.as_os_str(), None)?;
        (p.canonicalize().ok()? != me).then_some(p)
    })
}

/// Become `cmd`, keeping `lock` held by it. Exit code on failure.
#[cfg(unix)]
fn exec_holding(mut cmd: Command, lock: Option<WcLock>) -> i32 {
    use std::os::unix::process::CommandExt;
    if let Some(l) = &lock
        && let Err(e) = l.keep_across_exec()
    {
        eprintln!("paseo jj shim: {e}");
        return 1;
    }
    let err = cmd.exec();
    eprintln!("paseo shim: {}: {err}", program(&cmd).to_string_lossy());
    127
}

/// No `exec` on Windows: run it, holding the lock until it ends.
#[cfg(not(unix))]
fn exec_holding(mut cmd: Command, lock: Option<WcLock>) -> i32 {
    let status = cmd.status();
    drop(lock);
    match status {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("paseo shim: {}: {e}", program(&cmd).to_string_lossy());
            127
        }
    }
}

fn program(cmd: &Command) -> &OsStr {
    cmd.get_program()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jj(line: &str, shared: bool) -> Result<(), String> {
        let words: Vec<&str> = line.split_whitespace().collect();
        jj_verdict(&JjArgs::parse(&words), shared)
    }

    fn git(line: &str) -> Result<(), String> {
        let words: Vec<&str> = line.split_whitespace().collect();
        git_verdict(&GitArgs::parse(&words))
    }

    #[test]
    fn jj_refuses_what_paseo_owns_in_any_mode() {
        for line in [
            "op restore abc",
            "operation abandon ..abc",
            "--no-pager op restore abc",
            "util gc",
            "workspace add ../x",
            "workspace forget paseo-x",
            "workspace rename y",
            "git init",
            "-R . git clone https://x",
        ] {
            assert!(jj(line, false).is_err(), "{line} should be refused");
        }
        for line in [
            "st",
            "log -r ::@",
            "op log",
            "op revert abc",
            "workspace list",
            // Runs Paseo's recovery instead (paseo_jj::stale).
            "workspace update-stale",
            "git fetch",
            "git push -b feat",
            "util snapshot",
            "new",
            "commit -m wip",
            "op restore --help",
            "--version",
        ] {
            assert_eq!(jj(line, false), Ok(()), "{line} should pass");
        }
    }

    #[test]
    fn sharing_protects_edits_and_allows_navigation_and_rebase() {
        for line in [
            "abandon",
            "abandon @",
            "abandon -r @",
            "commit -m wip",
            "ci -m wip",
            "squash",
            "squash -m msg",
            "squash --from @ --into abc",
            "split -m first",
        ] {
            assert!(jj(line, true).is_err(), "{line} should be refused");
            assert!(jj(line, false).is_ok(), "{line} is fine alone");
        }
        for line in [
            "new",
            "new -m next",
            "edit abc",
            "next",
            "prev",
            "rebase -o trunk()",
            "rebase -b @ -o main",
            "rebase -r=@ -d main",
            "commit -m wip src/a.rs",
            "commit -mwip src/a.rs",
            "squash src/a.rs",
            "squash -r abc",
            "split -m first src/a.rs",
            "abandon xyz",
            "rebase -s xyz -o main",
            "describe -m hi",
            "st",
            "diff",
            "git push -b feat",
        ] {
            assert_eq!(jj(line, true), Ok(()), "{line} should pass shared");
        }
    }

    #[test]
    fn git_runs_reads_and_refuses_writes_with_the_jj_way() {
        for line in [
            "status",
            "-C sub diff --stat",
            "--no-pager log -5",
            "rev-parse --show-toplevel",
            "remote",
            "remote -v",
            "remote get-url origin",
            "config --get user.name",
            "config user.name",
            "config get user.name",
            "config --list",
            "worktree list",
            "version",
            "--version",
            "symbolic-ref --quiet HEAD",
        ] {
            assert_eq!(git(line), Ok(()), "{line} should pass");
        }
        for (line, hint) in [
            ("commit -m x", "jj commit"),
            ("add .", "no staging area"),
            ("push origin main", "jj git push -b"),
            ("pull", "jj git fetch"),
            ("checkout -b x", "jj new"),
            ("stash", "jj new"),
            ("-c x=y branch feature", "jj bookmark"),
            ("remote add o url", "jj equivalent"),
            ("config user.name me", "jj equivalent"),
            ("config --unset user.name", "jj equivalent"),
            ("worktree add ../x", "ask the user"),
            ("symbolic-ref HEAD refs/heads/x", "jj equivalent"),
        ] {
            let err = git(line).expect_err(line);
            assert!(err.contains(hint), "{line}: {err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn git_makes_repositories_only_outside_managed_ones() -> std::io::Result<()> {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let (ws, out) = (root.join("ws"), root.join("out"));
        for d in [
            "ws/.jj",
            "ws/.git",
            "ws/sub",
            "other/.jj",
            "out",
            "bare/objects",
            "plain/.git",
        ] {
            std::fs::create_dir_all(root.join(d))?;
        }
        std::fs::write(root.join("bare/HEAD"), "")?;
        symlink(&ws, out.join("into-ws"))?;
        symlink(ws.join("missing"), out.join("dangling"))?;
        symlink(&out, ws.join("escape"))?;
        let allows = |line: &str| {
            let line = line.replace("OUT", &out.to_string_lossy());
            let words: Vec<&str> = line.split_whitespace().collect();
            let args = GitArgs::parse(&words);
            let start = args
                .dir
                .as_deref()
                .map_or_else(|| ws.clone(), |d| ws.join(d));
            assert!(git_verdict(&args).is_err(), "{line} needs the target check");
            creates_repo_outside(&args, &start)
        };
        for line in [
            "init OUT",
            "init --quiet OUT/new/deep",
            "init -q --bare -b main OUT/new",
            "init --initial-branch=main ../out/new",
            "init --template= -- OUT/new",
            "init escape/new",
            "-c init.defaultBranch=main init OUT/new",
            "-C sub init ../../out/new",
            "-C sub -C .. init ../out/new",
            "clone . OUT/new",
            "clone --depth 1 --branch=main https://example.com/a.git OUT/new",
        ] {
            assert!(allows(line), "{line} should pass");
        }
        for line in [
            "init",
            "init .",
            "init sub/new",
            "init OUT/../ws/new",
            "init OUT/into-ws/new",
            "init OUT/dangling",
            "init OUT/dangling/new",
            "init OUT/missing/../new",
            "init ../other/new",
            "init .git/new",
            "init ../plain/.git/new",
            "init ../plain/.GIT/new",
            "init ../bare",
            "init ../bare/new",
            "init OUT/a OUT/b",
            "init --separate-git-dir sub OUT/new",
            "init --separate-git-dir=sub OUT/new",
            "init --template=sub OUT/new",
            "--git-dir sub init OUT/new",
            "--git-dir=sub init OUT/new",
            "--work-tree=sub init OUT/new",
            "-c core.worktree=sub init OUT/new",
            "-C ../out -C ../ws init new",
            "clone https://example.com/a.git",
            "clone https://example.com/a.git sub/new",
            "clone --separate-git-dir=sub . OUT/new",
            "clone -c core.worktree=sub . OUT/new",
            "worktree add OUT/new",
            "commit -m OUT/new",
            "push OUT/new",
        ] {
            assert!(!allows(line), "{line} should be refused");
        }
        Ok(())
    }

    #[test]
    fn the_prefix_names_the_agent_and_the_real_git() {
        let p = jj_prefix(Some("agt_1"), Some(Path::new("/usr/bin/git")));
        assert_eq!(
            p,
            vec![
                OsString::from("--config"),
                "operation.username=agt_1".into(),
                "--config".into(),
                "git.executable-path=\"/usr/bin/git\"".into(),
            ]
        );
        assert!(jj_prefix(None, None).is_empty());
    }
}
