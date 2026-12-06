//! `Project.root_commit` and the rest of a project's identity read from jj:
//! the repository's first commit, which clones and forks share even when
//! their remotes differ (upstream vs fork), the remote keys, and whether the
//! clone is shallow. Not stored: read at open, at daemon start, and when the
//! op-heads watcher sees an operation, kept in memory per daemon run.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, RwLock};

use paseo_jj::Jj;

/// What jj says about one project path, beside its root.
#[derive(Clone, Debug, Default, PartialEq)]
struct Identity {
    remotes: Vec<String>,
    shallow: bool,
}

/// Project path -> root commit id.
static ROOTS: LazyLock<RwLock<HashMap<String, String>>> = LazyLock::new(Default::default);

/// Project path -> its remote keys and shallowness.
static IDENTITY: LazyLock<RwLock<HashMap<String, Identity>>> = LazyLock::new(Default::default);

/// The first commit on the first-parent line of `trunk()` (the default
/// branch, which every clone of the repo shares), else of `@`. First-parent
/// picks one root when a merge brought in an unrelated history, the same one
/// in every clone. `~@` leaves out the working-copy commit of a repo with no
/// commits yet, whose id changes on every snapshot.
const REVSET: &str =
    "coalesce(first_ancestors(trunk()) & root()+, first_ancestors(@) & root()+ & ~@)";

/// The root commit of project `path`, if known. Absent while the clone is
/// shallow: its first commit is the shallow boundary, not the repository's.
pub fn cached(path: &str) -> Option<String> {
    if shallow(path) {
        return None;
    }
    ROOTS.read().ok()?.get(path).cloned()
}

/// Project `path`'s remote keys (`Project.remotes`), as last read.
pub fn remotes(path: &str) -> Vec<String> {
    identity(path).remotes
}

/// Whether project `path` is a shallow clone, as last read.
pub fn shallow(path: &str) -> bool {
    identity(path).shallow
}

fn identity(path: &str) -> Identity {
    IDENTITY
        .read()
        .ok()
        .and_then(|m| m.get(path).cloned())
        .unwrap_or_default()
}

/// Read the remote keys and shallowness of the repo at `root` (project
/// `path`) and store them. True when they differ from what was stored.
pub async fn record(jj: &Jj, path: &str, root: &Path) -> bool {
    let now = Identity {
        remotes: crate::remote::keys(jj, root).await,
        shallow: is_shallow(root),
    };
    let was_shallow = identity(path).shallow;
    if was_shallow && !now.shallow {
        // jj imported the shallow history into its index with no parents on
        // the boundary commits; `debug reindex` rebuilds it from the now
        // complete git history, so the root reads the real first commit.
        if let Err(e) = jj.read(root).run(&["debug", "reindex"]).await {
            tracing::warn!(project = %path, "jj reindex after unshallow: {}", e.message);
        }
    }
    let Ok(mut map) = IDENTITY.write() else {
        return false;
    };
    map.insert(path.to_string(), now.clone()) != Some(now)
}

/// A shallow clone has a `shallow` file in its git dir: `.git/` when
/// colocated, jj's own git store otherwise.
fn is_shallow(root: &Path) -> bool {
    [".git/shallow", ".jj/repo/store/git/shallow"]
        .iter()
        .any(|p| root.join(p).is_file())
}

/// Learn project `path`'s root commit unless already known; true when newly
/// learned. A repo without commits, or a shallow one, caches nothing, so a
/// later call retries.
pub async fn learn(jj: &Jj, path: &str) -> bool {
    if cached(path).is_some() || shallow(path) {
        return false;
    }
    let out = jj
        .read(Path::new(path))
        .run(&[
            "log",
            "--no-graph",
            "-r",
            REVSET,
            "-T",
            "commit_id ++ \"\\n\"",
        ])
        .await;
    let Some(root) = out.ok().and_then(|o| {
        o.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_string)
    }) else {
        return false;
    };
    let Ok(mut roots) = ROOTS.write() else {
        return false;
    };
    roots.insert(path.to_string(), root).is_none()
}
