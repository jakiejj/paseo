//! Fast-forward-only pushes of protected bookmarks (docs/jj.md, "Protected
//! bookmarks"). Shared by the agent `jj` shim and the daemon's `jj.git.push`.
//!
//! jj pushes with a lease on the remote bookmark it last saw. Agents in jj
//! workspaces of one repo share those remote bookmarks, so after agent A pushes
//! `main`, agent B's lease already matches A's commit, and a sideways move of
//! `main` replaces A's commit on the remote without an error. The guard runs the
//! push with `--dry-run` first and refuses one that moves a protected bookmark
//! backward or sideways, or deletes it.
//!
//! No fetch first: a remote that moved since jj last saw it fails the push's
//! lease anyway, so the dry run's view of the remote is either current or moot.
//!
//! The one place Paseo reads jj's human output: no template describes a push.
//! `daemon/tests/shim.rs` pins the format against the real jj.

use std::collections::BTreeSet;
use std::path::Path;

/// The flag that lets a push move a protected bookmark backward or sideways.
/// The shim removes it before running jj.
pub const OVERRIDE_FLAG: &str = "--paseo-allow-rewrite";

/// `jj log -r 'trunk()' -T TRUNK_NAMES`: the trunk bookmark's names, one per line.
pub const TRUNK_NAMES: &str = r#"remote_bookmarks.map(|b| b.name()).join("\n") ++ "\n""#;

/// Where the project lists extra protected bookmarks:
/// `[jj] protected_bookmarks = ["release"]` in `.paseo/config.toml`.
pub const PROJECT_CONFIG: &str = ".paseo/config.toml";

/// What a push would do to one bookmark that loses commits on the remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LossyMove {
    pub remote: String,
    pub bookmark: String,
    /// `move backward from 1a2b to 3c4d`, as jj wrote it.
    pub what: String,
}

/// The `jj git push` args for the dry run: the agent's args without output
/// controls that hide or colour the plan, then `--dry-run --color=never`.
pub fn dry_run_args(push_args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(push_args.len() + 2);
    let mut skip_value = false;
    for a in push_args {
        if skip_value {
            skip_value = false;
            continue;
        }
        match a.as_str() {
            "--quiet" | "--dry-run" => {}
            "--color" => skip_value = true,
            s if s.starts_with("--color=") => {}
            _ => out.push(a.clone()),
        }
    }
    out.push("--dry-run".into());
    out.push("--color=never".into());
    out
}

/// The protected bookmarks: the trunk's names (`trunk_names`, the output of
/// [`TRUNK_NAMES`]) and the project's `[jj] protected_bookmarks` at `root`.
/// A project file that does not parse adds nothing.
pub fn protected(root: &Path, trunk_names: &str) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = trunk_names
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    out.extend(project_protected(root));
    out
}

fn project_protected(root: &Path) -> Vec<String> {
    #[derive(serde::Deserialize, Default)]
    struct File {
        #[serde(default)]
        jj: Section,
    }
    #[derive(serde::Deserialize, Default)]
    struct Section {
        #[serde(default)]
        protected_bookmarks: Vec<String>,
    }
    std::fs::read_to_string(root.join(PROJECT_CONFIG))
        .ok()
        .and_then(|s| toml::from_str::<File>(&s).ok())
        .map(|f| f.jj.protected_bookmarks)
        .unwrap_or_default()
}

/// The moves in a `jj git push --dry-run` report that drop commits from the
/// remote, for bookmarks in `protected`. jj writes the plan as
///
/// ```text
/// Changes to push to origin:
///   bookmark: main [move sideways from c9d26569e215 to ec4e3d34237d]
/// ```
pub fn lossy_moves(report: &str, protected: &BTreeSet<String>) -> Vec<LossyMove> {
    let mut remote = String::new();
    let mut out = Vec::new();
    for line in report.lines() {
        if let Some(r) = line
            .strip_prefix("Changes to push to ")
            .and_then(|r| r.strip_suffix(':'))
        {
            remote = r.to_string();
            continue;
        }
        let Some(rest) = line.trim_start().strip_prefix("bookmark: ") else {
            continue;
        };
        let Some((name, what)) = rest.split_once(" [") else {
            continue;
        };
        let what = what.trim_end_matches(']');
        let lossy = what.starts_with("move sideways")
            || what.starts_with("move backward")
            || what.starts_with("delete");
        // jj quotes a name that is not a plain symbol; the project's list has it as it is.
        let listed = || {
            protected.contains(name) || protected.iter().any(|p| crate::symbol::quote(p) == name)
        };
        if lossy && listed() {
            out.push(LossyMove {
                remote: remote.clone(),
                bookmark: name.to_string(),
                what: what.to_string(),
            });
        }
    }
    out
}

/// What the agent reads when the guard refuses a push.
pub fn refusal(moves: &[LossyMove]) -> String {
    let list = moves
        .iter()
        .map(|m| format!("{}@{} ({})", m.bookmark, m.remote, m.what))
        .collect::<Vec<_>>()
        .join(", ");
    let first = moves.first().map_or("main", |m| m.bookmark.as_str());
    format!(
        "Paseo refused `jj git push`: it would drop commits that are already on the remote from \
         protected bookmark {list}. Someone else pushed first. Rebase your changes onto the \
         remote bookmark with `jj rebase -r '<your changes>' -o {first}@<remote>`. Use -r, not -s \
         or -b, which also move other agents' changes stacked on yours. Then set {first} on \
         your top change and push again. To rewrite {first} on purpose, add {OVERRIDE_FLAG}."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    const REPORT: &str = "Changes to push to origin:
  bookmark: feat [move backward from 205e5fbc0d8d to c9d26569e215]
  bookmark: main [move sideways from c9d26569e215 to ec4e3d34237d]
  bookmark: release [delete from 205e5fbc0d8d]
  bookmark: next [move forward from 205e5fbc0d8d to c9d26569e215]
  bookmark: trunk [add to c9d26569e215]
Dry-run requested, not pushing.
";

    #[test]
    fn only_protected_bookmarks_that_lose_commits_count() {
        let moves = lossy_moves(REPORT, &set(&["main", "release", "next", "trunk"]));
        let names: Vec<_> = moves.iter().map(|m| m.bookmark.as_str()).collect();
        assert_eq!(names, ["main", "release"]);
        assert_eq!(moves[0].remote, "origin");
        assert_eq!(
            moves[0].what,
            "move sideways from c9d26569e215 to ec4e3d34237d"
        );
    }

    #[test]
    fn feature_rewrites_pass() {
        assert!(lossy_moves(REPORT, &set(&["trunk"])).is_empty());
    }

    #[test]
    fn a_protected_name_jj_quotes_still_matches() {
        let report = "Changes to push to origin:\n  bookmark: \"release,1\" [move sideways from c9d26569e215 to ec4e3d34237d]\n";
        assert_eq!(lossy_moves(report, &set(&["release,1"])).len(), 1);
        assert_eq!(lossy_moves(report, &set(&["\"release,1\""])).len(), 1);
    }

    #[test]
    fn the_dry_run_shows_the_plan_whatever_the_agent_asked_for() {
        let args: Vec<String> = ["git", "push", "--quiet", "--color", "always", "-b", "main"]
            .map(String::from)
            .into();
        assert_eq!(
            dry_run_args(&args),
            ["git", "push", "-b", "main", "--dry-run", "--color=never"]
        );
    }

    #[test]
    fn the_project_adds_protected_bookmarks() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join(".paseo"))?;
        std::fs::write(
            dir.path().join(PROJECT_CONFIG),
            "[jj]\nprotected_bookmarks = [\"release\"]\n",
        )?;
        assert_eq!(protected(dir.path(), "main\n\n"), set(&["main", "release"]));
        Ok(())
    }

    #[test]
    fn the_refusal_names_the_bookmark_and_the_override() {
        let msg = refusal(&lossy_moves(REPORT, &set(&["main"])));
        assert!(msg.contains("main@origin (move sideways"), "{msg}");
        assert!(msg.contains(OVERRIDE_FLAG), "{msg}");
        // -s and -b also move other agents' changes stacked on the agent's own.
        assert!(msg.contains("jj rebase -r '<your changes>'"), "{msg}");
    }
}
