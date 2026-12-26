use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, RwLock};

use paseo_jj::Jj;

#[derive(Clone, Debug, Default, PartialEq)]
struct Identity {
    remotes: Vec<String>,
    shallow: bool,
}

static ROOTS: LazyLock<RwLock<HashMap<String, String>>> = LazyLock::new(Default::default);

static IDENTITY: LazyLock<RwLock<HashMap<String, Identity>>> = LazyLock::new(Default::default);

const REVSET: &str =
    "coalesce(first_ancestors(trunk()) & root()+, first_ancestors(@) & root()+ & ~@)";

pub fn cached(path: &str) -> Option<String> {
    if shallow(path) {
        return None;
    }
    ROOTS.read().ok()?.get(path).cloned()
}

pub fn remotes(path: &str) -> Vec<String> {
    identity(path).remotes
}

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

pub async fn record(jj: &Jj, path: &str, root: &Path) -> bool {
    let now = Identity {
        remotes: crate::remote::keys(jj, root).await,
        shallow: is_shallow(root),
    };
    let was_shallow = identity(path).shallow;
    if was_shallow
        && !now.shallow
        && let Err(e) = jj.read(root).run(&["debug", "reindex"]).await
    {
        tracing::warn!(project = %path, "jj reindex after unshallow: {}", e.message);
    }
    let Ok(mut map) = IDENTITY.write() else {
        return false;
    };
    map.insert(path.to_string(), now.clone()) != Some(now)
}

fn is_shallow(root: &Path) -> bool {
    [".git/shallow", ".jj/repo/store/git/shallow"]
        .iter()
        .any(|p| root.join(p).is_file())
}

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
