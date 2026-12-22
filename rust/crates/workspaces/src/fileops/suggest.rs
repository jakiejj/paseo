//! Directory autocomplete for adding a project (spec 3.10).
//!
//! A query with a `/` (or starting with `~`) browses: the part up to the last
//! `/` is a directory, the rest filters its children. A bare word searches
//! directory names under the home directory, breadth first and shallow, and
//! does not descend into git repositories (their subfolders are rarely
//! projects and would eat the scan budget).
//!
//! A folder on a dead mount never answers, so every filesystem call goes
//! through [`search_fs::Guard`]: a stalled folder is skipped and a search
//! answers with what it found by its deadline, as TS does.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use paseo_core::Permission;
use paseo_core::{ApiError, MethodOpts, Registry, internal};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::search_fs::{self, Guard, Kind, RealFs};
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

/// Whether the entry is a directory, following symlinks. A stalled answer is no.
fn is_dir(fs: &Guard, kind: Kind, path: &Path) -> bool {
    match kind {
        Kind::Dir => true,
        Kind::Symlink => fs.is_dir(path) == Some(true),
        Kind::File | Kind::Other => false,
    }
}

fn suggestion(path: PathBuf, git: bool) -> Suggestion {
    Suggestion {
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        git,
        path: path.to_string_lossy().into_owned(),
    }
}

pub fn suggest(home: &Path, query: &str, limit: usize) -> Vec<Suggestion> {
    let fs = Guard::new(
        Arc::new(RealFs),
        search_fs::READ_TIMEOUT,
        search_fs::DEADLINE,
    );
    suggest_in(&fs, home, query, limit)
}

fn suggest_in(fs: &Guard, home: &Path, query: &str, limit: usize) -> Vec<Suggestion> {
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
        return browse(fs, home, "", limit);
    }
    match expanded.rfind('/') {
        Some(i) => {
            let (dir, term) = expanded.split_at(i + 1);
            let dir = if Path::new(dir).is_absolute() {
                PathBuf::from(dir)
            } else {
                home.join(dir)
            };
            browse(fs, &dir, term, limit)
        }
        None => search(fs, home, &expanded, limit),
    }
}

fn browse(fs: &Guard, dir: &Path, term: &str, limit: usize) -> Vec<Suggestion> {
    let term = term.to_lowercase();
    let show_hidden = term.starts_with('.');
    let Some(entries) = fs.read_dir(dir) else {
        return vec![];
    };
    let mut hits: Vec<((u8, i64), String, PathBuf)> = vec![];
    for e in entries {
        if fs.expired() {
            break;
        }
        let name = e.name;
        if name.starts_with('.') && !show_hidden {
            continue;
        }
        let path = dir.join(&name);
        if !is_dir(fs, e.kind, &path) {
            continue;
        }
        if let Some(r) = rank(&term, &name, true) {
            hits.push((r, name.to_lowercase(), path));
        }
    }
    hits.sort();
    hits.into_iter()
        .take(limit)
        .map(|(_, _, p)| {
            let git = fs.exists(&p.join(".git")) == Some(true);
            suggestion(p, git)
        })
        .collect()
}

fn search(fs: &Guard, home: &Path, term: &str, limit: usize) -> Vec<Suggestion> {
    let term = term.to_lowercase();
    let mut queue = VecDeque::from([(home.to_path_buf(), 0usize)]);
    let mut scanned = 0usize;
    // (tier, depth, path length, path, git)
    let mut hits: Vec<(u8, usize, usize, PathBuf, bool)> = vec![];
    // Past the deadline the walk stops and answers with what it found.
    while let Some((dir, depth)) = queue.pop_front().filter(|_| !fs.expired()) {
        let Some(entries) = fs.read_dir(&dir) else {
            continue;
        };
        for e in entries {
            if fs.expired() {
                break;
            }
            scanned += 1;
            if scanned > WALK_CAP {
                break;
            }
            let name = e.name;
            if name.starts_with('.') || SKIP.contains(&name.as_str()) {
                continue;
            }
            // Symlinked directories are listed but not walked (no cycles).
            let path = dir.join(&name);
            let real_dir = e.kind == Kind::Dir;
            if !is_dir(fs, e.kind, &path) {
                continue;
            }
            let matched = rank(&term, &name, false);
            let descend = real_dir && depth + 1 < WALK_DEPTH;
            // Unknown (stalled) counts as neither a repo nor walkable.
            let git = if matched.is_some() || descend {
                fs.exists(&path.join(".git"))
            } else {
                None
            };
            if let Some((tier, _)) = matched {
                let len = path.as_os_str().len();
                hits.push((tier, depth, len, path.clone(), git == Some(true)));
            }
            if descend && git == Some(false) {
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
        .map(|(_, _, _, p, git)| suggestion(p, git))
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

    /// A read on a dead network mount never returns. The folder is skipped
    /// until the read settles, the reads behind it carry on, and a search
    /// answers with what it found instead of hanging (TS
    /// directory-suggestions.test.ts "stalled folder reads").
    mod stalled {
        use super::super::search_fs::{self, Entry, Guard, RealFs, SearchFs};
        use super::*;
        use std::collections::HashSet;
        use std::sync::{Condvar, Mutex};
        use std::time::{Duration, Instant};

        const READ_TIMEOUT: Duration = Duration::from_millis(150);
        const DEADLINE: Duration = Duration::from_secs(2);

        /// The real filesystem, except that folders in `stalled` never answer
        /// until the mount recovers. After that they answer like any other.
        struct StallingFs {
            stalled: HashSet<PathBuf>,
            recovered: Mutex<bool>,
            settle: Condvar,
            started: Mutex<Vec<String>>,
            delay: Duration,
        }

        impl SearchFs for StallingFs {
            fn read_dir(&self, dir: &Path) -> Option<Vec<Entry>> {
                let name = dir.file_name().map(|n| n.to_string_lossy().into_owned());
                self.started
                    .lock()
                    .expect("lock")
                    .push(name.unwrap_or_default());
                if self.stalled.contains(dir) {
                    let recovered = self.recovered.lock().expect("lock");
                    if !*recovered {
                        drop(self.settle.wait_while(recovered, |r| !*r).expect("lock"));
                        return Some(vec![]);
                    }
                }
                std::thread::sleep(self.delay);
                let mut list = RealFs.read_dir(dir)?;
                list.sort_by(|a, b| a.name.cmp(&b.name));
                Some(list)
            }
            fn is_dir(&self, path: &Path) -> bool {
                RealFs.is_dir(path)
            }
            fn exists(&self, path: &Path) -> bool {
                RealFs.exists(path)
            }
        }

        // Each timing test needs both production slots to itself.
        static TEST_LOCK: Mutex<()> = Mutex::new(());
        struct Mount {
            _serial: std::sync::MutexGuard<'static, ()>,
            root: tempfile::TempDir,
            fs: Arc<StallingFs>,
        }

        impl Mount {
            fn new(folders: &[&str], stalled: &[&str], delay: Duration) -> Self {
                let serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let root = tempfile::tempdir().expect("tempdir");
                for f in folders {
                    std::fs::create_dir_all(root.path().join(f)).expect("mkdir");
                }
                let fs = Arc::new(StallingFs {
                    stalled: stalled.iter().map(|s| root.path().join(s)).collect(),
                    recovered: Mutex::new(false),
                    settle: Condvar::new(),
                    started: Mutex::default(),
                    delay,
                });
                Self {
                    root,
                    fs,
                    _serial: serial,
                }
            }

            fn search(&self, home: &str, deadline: Duration) -> Vec<String> {
                let home = self.root.path().join(home);
                let guard = Guard::new(self.fs.clone(), READ_TIMEOUT, deadline);
                suggest_in(&guard, &home, "match", 30)
                    .into_iter()
                    .map(|s| {
                        Path::new(&s.path)
                            .strip_prefix(&home)
                            .expect("under home")
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect()
            }

            fn starts(&self, name: &str) -> usize {
                let started = self.fs.started.lock().expect("lock");
                started.iter().filter(|n| *n == name).count()
            }

            /// Settles every stalled read and waits until no path is skipped.
            fn recover(&self) {
                *self.fs.recovered.lock().expect("lock") = true;
                self.fs.settle.notify_all();
                let until = Instant::now() + Duration::from_secs(5);
                while self.fs.stalled.iter().any(|p| search_fs::is_stalled(p)) {
                    assert!(Instant::now() < until, "stalled reads never settled");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }

        impl Drop for Mount {
            fn drop(&mut self) {
                // Settle the stalled reads so no worker stays stuck after the test.
                *self.fs.recovered.lock().unwrap_or_else(|e| e.into_inner()) = true;
                self.fs.settle.notify_all();
            }
        }

        #[test]
        fn skips_a_stalled_folder_keeps_its_siblings_and_reads_it_again_once_it_settles() {
            let m = Mount::new(
                &["a-stalled/inner-match", "b-healthy/inner-match"],
                &["a-stalled"],
                Duration::ZERO,
            );
            let first = m.search(".", DEADLINE);
            let after_first = m.starts("a-stalled");
            let second = m.search(".", DEADLINE);
            let after_second = m.starts("a-stalled");
            m.recover();
            let third = m.search(".", DEADLINE);
            assert_eq!(first, ["b-healthy/inner-match"]);
            assert_eq!(second, ["b-healthy/inner-match"]);
            assert_eq!((after_first, after_second), (1, 1));
            assert_eq!(m.starts("a-stalled"), 2);
            assert_eq!(third, ["a-stalled/inner-match", "b-healthy/inner-match"]);
        }

        #[test]
        fn keeps_searching_other_trees_after_one_walk_meets_two_stalled_folders() {
            let m = Mount::new(
                &[
                    "home/a-stalled/inner-match",
                    "home/b-stalled/inner-match",
                    "home/c-match/inner-match",
                    "project/src-match/inner-match",
                ],
                &["home/a-stalled", "home/b-stalled"],
                Duration::ZERO,
            );
            m.search("home", Duration::from_secs(1));
            let project = m.search("project", Duration::from_secs(1));
            assert_eq!(project, ["src-match", "src-match/inner-match"]);
        }

        #[test]
        fn reads_past_more_stalled_folders_than_the_daemon_has_threads() {
            let stalled = [
                "a-stalled",
                "b-stalled",
                "c-stalled",
                "d-stalled",
                "e-stalled",
            ];
            let folders: Vec<String> = stalled
                .iter()
                .chain(&["f-healthy"])
                .map(|n| format!("{n}/inner-match"))
                .collect();
            let folders: Vec<&str> = folders.iter().map(String::as_str).collect();
            let m = Mount::new(&folders, &stalled, Duration::ZERO);
            assert_eq!(m.search(".", DEADLINE), ["f-healthy/inner-match"]);
        }

        #[test]
        fn shares_one_read_among_searches_waiting_on_the_same_folder() {
            let m = Mount::new(
                &["a-stalled/inner-match", "b-healthy/inner-match"],
                &["a-stalled"],
                Duration::ZERO,
            );
            std::thread::scope(|s| {
                for _ in 0..8 {
                    s.spawn(|| m.search(".", DEADLINE));
                }
            });
            assert_eq!(m.starts("a-stalled"), 1);
        }

        #[test]
        fn answers_with_partial_results_at_the_deadline() {
            let m = Mount::new(
                &["a-stalled/inner-match", "b-match/inner-match"],
                &["a-stalled"],
                Duration::ZERO,
            );
            assert_eq!(m.search(".", Duration::from_millis(100)), ["b-match"]);
            assert_eq!(m.starts("b-match"), 0);
        }

        #[test]
        fn stops_listing_folders_once_the_deadline_has_passed() {
            let names: Vec<String> = (0..30).map(|i| format!("empty-{i}")).collect();
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let m = Mount::new(&names, &[], Duration::from_millis(20));
            m.search(".", Duration::from_millis(150));
            let at_deadline = m.fs.started.lock().expect("lock").len();
            assert!(at_deadline <= names.len());
            std::thread::sleep(Duration::from_millis(200));
            let after = m.fs.started.lock().expect("lock").len();
            assert!(after - at_deadline <= 1, "{at_deadline} -> {after}");
        }
    }
}
