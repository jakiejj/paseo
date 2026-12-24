//! Which files under a Paseo home file methods refuse, as the TypeScript
//! daemon's `daemon-state-guard.ts` decides it:
//!
//! - secrets are refused to every caller, owners included;
//! - user content is open to every caller the method accepts;
//! - the rest, such as `config.toml` and `build-pool`, is for owners.

use std::path::{Path, PathBuf};

use super::files::normalize;

/// Directories that hold user content the app reads back: uploads, provider
/// image outputs, desktop attachments, plans and projectless workspaces.
/// Worktree roots are configurable, so [`Home::new`] takes them.
const USER_CONTENT: &[&str] = &[
    "uploads",
    "paseo-attachments",
    "desktop-attachments",
    "plans",
    "workspaces",
];

/// The TypeScript daemon's top-level secret files.
const TS_SECRETS: &[&str] = &[
    "local-credential",
    "daemon-keypair.json",
    "client-keypair.json",
    "hub-relationship",
    "hub-credentials.json",
    "hosts.json",
];

/// This daemon's token and key files, with those of its CLI and desktop app.
const SECRETS: &[&str] = &[
    "cli-token",
    "desktop-token",
    "relay-keypair.json",
    "remotes.json",
    "et-tokens.json",
];

/// This daemon's top-level secret directories: the agent holder's secret and
/// socket, and the LAN key.
const SECRET_DIRS: &[&str] = &["agent-holder", "lan"];

/// `name` is one of `secrets`, a copy with a suffix (`cli-token.bak`) or an
/// atomic write's temp file (`.hosts.json.<id>`).
fn is_named(name: &str, secrets: &[&str]) -> bool {
    let name = name.strip_prefix('.').unwrap_or(name);
    secrets.iter().any(|secret| {
        name.strip_prefix(secret)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

/// TS `isBlanketBannedSecret`.
fn is_ts_secret(relative: &Path) -> bool {
    let relative = relative.to_string_lossy().to_lowercase();
    let first = relative.split(['/', '\\']).next().unwrap_or_default();
    first == "terminal-worker"
        || first
            .strip_prefix('.')
            .unwrap_or(first)
            .starts_with("hosts-")
        || is_named(first, TS_SECRETS)
}

/// The database holds tokens and keys too. Upgrades and backups copy it, and
/// their scratch homes, into subdirectories, so names count at any depth.
fn is_secret(relative: &Path) -> bool {
    relative.iter().enumerate().any(|(depth, name)| {
        let name = name.to_string_lossy().to_lowercase();
        (depth == 0 && SECRET_DIRS.contains(&name.as_str()))
            || is_named(&name, SECRETS)
            || name.starts_with(".paseo-tmp-")
            || name.ends_with(".sock")
            || name
                .split(".db")
                .skip(1)
                .any(|rest| rest.is_empty() || rest.starts_with(['-', '.']))
    })
}

/// `path` with links resolved. What does not exist keeps its name under the
/// nearest directory that does (TS `normalizePathForIdentity`).
pub(crate) fn identity(path: &Path) -> PathBuf {
    let mut missing = vec![];
    for dir in path.ancestors() {
        if let Ok(mut real) = std::fs::canonicalize(dir) {
            real.extend(missing.into_iter().rev());
            return real;
        }
        missing.extend(dir.file_name());
    }
    path.to_path_buf()
}

pub(crate) struct Home {
    root: PathBuf,
    content: Vec<PathBuf>,
    ours: bool,
}

impl Home {
    /// `ours` marks this daemon's home, `false` the TypeScript daemon's.
    pub(crate) fn new(root: &Path, worktrees: &[&Path], ours: bool) -> Self {
        let root = identity(&normalize(root));
        let content = USER_CONTENT
            .iter()
            .map(Path::new)
            .chain(worktrees.iter().copied())
            .map(|dir| identity(&normalize(&root.join(dir))))
            // A worktree root at the home itself, or above it, opens nothing.
            .filter(|dir| !root.starts_with(dir))
            .collect();
        Self {
            root,
            content,
            ours,
        }
    }

    fn is_content(&self, path: &Path) -> bool {
        self.content.iter().any(|dir| path.starts_with(dir))
    }
}

/// The Paseo homes on this host, as one caller may use them.
pub(crate) struct DaemonState {
    pub(crate) homes: Vec<Home>,
    pub(crate) owner: bool,
}

impl DaemonState {
    /// Whether the caller may not use `path`, whose links are resolved.
    pub(crate) fn refuses(&self, path: &Path) -> bool {
        self.homes.iter().any(|home| {
            let Ok(relative) = path.strip_prefix(&home.root) else {
                return false;
            };
            let secret = home.ours && is_secret(relative);
            is_ts_secret(relative) || (!home.is_content(path) && (secret || !self.owner))
        })
    }

    pub(crate) fn is_home(&self, path: &Path) -> bool {
        self.homes.iter().any(|home| home.root == path)
    }

    /// Whether any path in directory `root` (resolved) can be refused. File
    /// methods never follow a link out of `root`, so most have none.
    pub(crate) fn reaches_into(&self, root: &Path) -> bool {
        self.homes.iter().any(|home| {
            home.root.starts_with(root) || (root.starts_with(&home.root) && !home.is_content(root))
        })
    }

    /// Whether the caller may not use `relative` under `root`: neither the
    /// entry itself, which renames and deletes act on, nor what it links to.
    pub(crate) fn refuses_in(&self, root: &Path, relative: &Path) -> bool {
        let root = identity(root);
        if !self.reaches_into(&root) {
            return false;
        }
        let path = normalize(&root.join(relative));
        let entry = match (path.parent(), path.file_name()) {
            (Some(dir), Some(name)) => identity(dir).join(name),
            _ => path.clone(),
        };
        self.refuses(&entry) || self.refuses(&identity(&path))
    }

    /// Whether moving, copying or deleting directory `dir` (resolved) would
    /// take a home, or secrets directly in `dir`, along.
    pub(crate) fn refuses_tree(&self, dir: &Path) -> bool {
        self.homes.iter().any(|home| home.root.starts_with(dir))
            || (self.reaches_into(dir)
                && std::fs::read_dir(dir)
                    .is_ok_and(|entries| entries.flatten().any(|e| self.refuses(&e.path()))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Paths that do not exist, so only names decide.
    fn refused(owner: bool, ours: bool, relative: &str) -> bool {
        let root = Path::new("/no/such/home");
        DaemonState {
            homes: vec![Home::new(root, &[Path::new("worktrees")], ours)],
            owner,
        }
        .refuses_in(root, Path::new(relative))
    }

    #[test]
    fn secrets_are_for_no_one() {
        for name in [
            "local-credential.1.tmp",
            ".daemon-keypair.json.12.ab",
            "Client-Keypair.json",
            "hub-relationship.invalid-1.json",
            ".hosts-1.tmp",
            "terminal-worker/w.json",
            "plans/../hosts.json",
        ] {
            assert!(
                refused(true, true, name) && refused(true, false, name),
                "{name}"
            );
        }
        for name in [
            "cli-token",
            "CLI-Token.bak",
            "desktop-token",
            "relay-keypair.json",
            "remotes.json",
            "et-tokens.json",
            "paseo.sock",
            "pty-0.1.0.sock",
            "lan/key.pem",
            "agent-holder/endpoint.json",
            ".paseo-tmp-c0a6.tmp",
            "paseo.db",
            "paseo.db-wal",
            "paseo.db.before-86b",
            "agent-runtime/legacy-1.db",
            "upgrade/upg_1.failed.agents.db-shm",
            "upgrade/pf-copy/relay-keypair.json",
        ] {
            assert!(refused(true, true, name), "{name}");
            assert!(!refused(true, false, name), "not a TS secret: {name}");
        }
    }

    #[test]
    fn owners_use_the_rest_and_others_only_user_content() {
        for name in [
            "",
            "config.toml",
            "daemon.log.1",
            "build-pool/limits.json",
            "build-pool/slot-0/rust/crates/lan/src/lib.rs",
            "agent-runtime/holder.log",
            "cli-tokens.md",
            "schema.dbml",
            "worktrees-old/a",
        ] {
            assert!(!refused(true, true, name), "{name}");
            assert!(refused(false, true, name), "{name}");
        }
        for name in [
            "uploads/a.png",
            "paseo-attachments/a.png",
            "desktop-attachments/a.png",
            "plans/p.md",
            "workspaces/wks_1/app.db",
            "worktrees/repo/cli-token",
            "../elsewhere",
        ] {
            assert!(!refused(false, true, name), "{name}");
        }
    }

    #[test]
    fn a_worktree_root_opens_only_what_it_holds() {
        let home = Path::new("/no/such/home");
        for (root, inside, open) in [
            ("trees", "trees/a", true),
            ("trees", "worktrees/a", false),
            ("/no/such/home", "a", false),
            ("..", "a", false),
        ] {
            let state = DaemonState {
                homes: vec![Home::new(home, &[Path::new(root)], true)],
                owner: false,
            };
            assert_eq!(!state.refuses_in(home, Path::new(inside)), open, "{root}");
        }
    }
}
