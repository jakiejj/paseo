//! Directory autocomplete for adding a project (spec 3.10).
//!
//! A query with a `/` (or starting with `~`) browses: the part up to the last
//! `/` is a directory, the rest filters its children. A bare word searches
//! directory names under the home directory, breadth first and shallow, and
//! does not descend into git repositories (their subfolders are rarely
//! projects and would eat the scan budget).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use paseo_core::Permission;
use paseo_core::{ApiError, MethodOpts, Registry, internal};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::files::fuzzy_score;

const DEFAULT_LIMIT: usize = 30;
const MAX_LIMIT: usize = 100;
const WALK_DEPTH: usize = 4;
const WALK_CAP: usize = 20_000;
/// Never worth walking into when looking for projects.
const SKIP: &[&str] = &[
    "node_modules",
    "target",
    "Library",
    "Applications",
    "vendor",
    "dist",
    "build",
    "__pycache__",
];

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SuggestParams {
    /// Absolute, `~/`-relative or home-relative path prefix, or a bare name.
    pub query: String,
    /// Default 30, max 100.
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Suggestion {
    /// Absolute path.
    pub path: String,
    pub name: String,
    /// Has a `.git` entry.
    pub git: bool,
}

/// Rank: 0 name starts with the term, 1 contains it, 2 fuzzy subsequence.
fn rank(term: &str, name: &str, fuzzy: bool) -> Option<(u8, i64)> {
    if term.is_empty() {
        return Some((0, 0));
    }
    let n = name.to_lowercase();
    if n.starts_with(term) {
        Some((0, 0))
    } else if n.contains(term) {
        Some((1, 0))
    } else if fuzzy {
        let q: Vec<char> = term.chars().collect();
        fuzzy_score(&q, &n).map(|s| (2, -s))
    } else {
        None
    }
}

fn is_dir(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_dir())
}

fn suggestion(path: PathBuf) -> Suggestion {
    Suggestion {
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        git: std::fs::symlink_metadata(path.join(".git")).is_ok(),
        path: path.to_string_lossy().into_owned(),
    }
}

pub fn suggest(home: &Path, query: &str, limit: usize) -> Vec<Suggestion> {
    let limit = limit.clamp(1, MAX_LIMIT);
    let q = query.trim();
    let expanded = if q == "~" {
        format!("{}/", home.display())
    } else if let Some(rest) = q.strip_prefix("~/") {
        format!("{}/{rest}", home.display())
    } else {
        q.to_string()
    };
    if expanded.is_empty() {
        return browse(home, "", limit);
    }
    match expanded.rfind('/') {
        Some(i) => {
            let (dir, term) = expanded.split_at(i + 1);
            let dir = if Path::new(dir).is_absolute() {
                PathBuf::from(dir)
            } else {
                home.join(dir)
            };
            browse(&dir, term, limit)
        }
        None => search(home, &expanded, limit),
    }
}

fn browse(dir: &Path, term: &str, limit: usize) -> Vec<Suggestion> {
    let term = term.to_lowercase();
    let show_hidden = term.starts_with('.');
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut hits: Vec<((u8, i64), String, PathBuf)> = vec![];
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') && !show_hidden {
            continue;
        }
        let path = e.path();
        if !is_dir(&path) {
            continue;
        }
        if let Some(r) = rank(&term, &name, true) {
            hits.push((r, name.to_lowercase(), path));
        }
    }
    hits.sort();
    hits.into_iter()
        .take(limit)
        .map(|(_, _, p)| suggestion(p))
        .collect()
}

fn search(home: &Path, term: &str, limit: usize) -> Vec<Suggestion> {
    let term = term.to_lowercase();
    let mut queue = VecDeque::from([(home.to_path_buf(), 0usize)]);
    let mut scanned = 0usize;
    // (tier, depth, path length, path)
    let mut hits: Vec<(u8, usize, usize, PathBuf)> = vec![];
    while let Some((dir, depth)) = queue.pop_front() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            scanned += 1;
            if scanned > WALK_CAP {
                break;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || SKIP.contains(&name.as_str()) {
                continue;
            }
            // Symlinked directories are listed but not walked (no cycles).
            let Ok(ft) = e.file_type() else { continue };
            let path = e.path();
            let real_dir = ft.is_dir();
            if !real_dir && !(ft.is_symlink() && is_dir(&path)) {
                continue;
            }
            if let Some((tier, _)) = rank(&term, &name, false) {
                let len = path.as_os_str().len();
                hits.push((tier, depth, len, path.clone()));
            }
            if real_dir
                && depth + 1 < WALK_DEPTH
                && std::fs::symlink_metadata(path.join(".git")).is_err()
            {
                queue.push_back((path, depth + 1));
            }
        }
        if scanned > WALK_CAP {
            break;
        }
    }
    hits.sort();
    hits.into_iter()
        .take(limit)
        .map(|(_, _, _, p)| suggestion(p))
        .collect()
}

pub(crate) fn register(reg: &mut Registry) {
    reg.method(
        "fs.suggest",
        // Browses the host outside workspaces: `workspace.write`, not TS's
        // `workspace.read` (docs/rs-accounts.md, "Classification").
        MethodOpts::client("Directory autocomplete for adding a project")
            .permission(Permission::WorkspaceWrite),
        |_req, p: SuggestParams| async move {
            let home =
                dirs::home_dir().ok_or_else(|| ApiError::unavailable("no home directory"))?;
            let limit = p.limit.unwrap_or(DEFAULT_LIMIT);
            tokio::task::spawn_blocking(move || suggest(&home, &p.query, limit))
                .await
                .map_err(internal)
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(s: &[Suggestion]) -> Vec<&str> {
        s.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn browse_and_search_under_home() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let h = home.path();
        for d in [
            "code/paseo/.git",
            "code/paseo/packages/inner",
            "code/other",
            "code/node_modules/paseo-dep",
            ".hidden/paseo-secret",
            "Documents",
        ] {
            std::fs::create_dir_all(h.join(d))?;
        }
        std::fs::write(h.join("code/notes.txt"), "x")?;

        // Browsing: `~/co` lists home children starting with "co".
        assert_eq!(names(&suggest(h, "~/co", 10)), ["code"]);
        // Trailing slash lists every child directory, files excluded.
        let got = suggest(h, "~/code/", 10);
        assert_eq!(names(&got), ["node_modules", "other", "paseo"]);
        assert!(got.iter().any(|s| s.name == "paseo" && s.git));
        // Home-relative and absolute queries browse the same way.
        assert_eq!(names(&suggest(h, "code/pa", 10)), ["paseo"]);
        let abs = format!("{}/code/oth", h.display());
        assert_eq!(names(&suggest(h, &abs, 10)), ["other"]);
        // Hidden entries only when asked for.
        assert!(
            names(&suggest(h, "~/", 10))
                .iter()
                .all(|n| !n.starts_with('.'))
        );
        assert_eq!(names(&suggest(h, "~/.hid", 10)), [".hidden"]);
        // Empty query lists home.
        assert_eq!(names(&suggest(h, "", 10)), ["code", "Documents"]);

        // Bare word: finds the repo, skips node_modules, hidden dirs and repo insides.
        let got = suggest(h, "paseo", 10);
        assert_eq!(names(&got), ["paseo"]);
        assert_eq!(got[0].path, h.join("code/paseo").to_string_lossy());
        assert!(suggest(h, "inner", 10).is_empty());
        // Missing directory: nothing, not an error.
        assert!(suggest(h, "/definitely/not/here/x", 10).is_empty());
        Ok(())
    }
}
