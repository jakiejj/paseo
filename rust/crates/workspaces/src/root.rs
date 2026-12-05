//! `Project.root_commit`: the repository's first commit, which clones and
//! forks share even when their remotes differ (upstream vs fork). Not stored:
//! jj reads it once per project path per daemon run, kept in memory.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, RwLock};

use paseo_jj::Jj;

/// Project path -> root commit id.
static ROOTS: LazyLock<RwLock<HashMap<String, String>>> = LazyLock::new(Default::default);

/// The first commit on the first-parent line of `trunk()` (the default
/// branch, which every clone of the repo shares), else of `@`. First-parent
/// picks one root when a merge brought in an unrelated history, the same one
/// in every clone. `~@` leaves out the working-copy commit of a repo with no
/// commits yet, whose id changes on every snapshot.
const REVSET: &str =
    "coalesce(first_ancestors(trunk()) & root()+, first_ancestors(@) & root()+ & ~@)";

/// The root commit learned for project `path`, if any.
pub fn cached(path: &str) -> Option<String> {
    ROOTS.read().ok()?.get(path).cloned()
}

/// Learn project `path`'s root commit unless already known; true when newly
/// learned. A repo without commits caches nothing, so a later call retries.
pub async fn learn(jj: &Jj, path: &str) -> bool {
    if cached(path).is_some() {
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
