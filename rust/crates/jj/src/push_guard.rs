use std::collections::BTreeSet;
use std::path::Path;

pub const OVERRIDE_FLAG: &str = "--paseo-allow-rewrite";

pub const TRUNK_NAMES: &str = r#"remote_bookmarks.map(|b| b.name()).join("\n") ++ "\n""#;

pub const PROJECT_CONFIG: &str = ".paseo/config.toml";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LossyMove {
    pub remote: String,
    pub bookmark: String,
    pub what: String,
}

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
        assert!(msg.contains("jj rebase -r '<your changes>'"), "{msg}");
    }
}
