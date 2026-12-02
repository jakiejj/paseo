//! A project's remote, normalized so two clones of one repository match
//! (`workspace.move` finds the target project by it).

use std::path::Path;

use crate::git;

/// `git@GitHub.com:o/r.git`, `ssh://git@github.com:22/o/r`,
/// `https://u:tok@github.com/o/r/` -> `github.com/o/r`. Scheme, userinfo and
/// port go, the host is lowercased (paths stay case-sensitive: not every
/// forge folds case), a trailing `/` and `.git` go and repeated `/` collapse.
/// Local paths (`/srv/r.git/`, `../r.git`, `C:\r.git`) and `file://` URLs
/// stay verbatim apart from trailing `/` (or `\`) trimming: a path names a
/// directory, so `.git` is part of it. `None` for an empty URL.
pub fn normalize(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let (host, path) = if let Some((scheme, rest)) = url.split_once("://") {
        if scheme.eq_ignore_ascii_case("file") {
            return local(url);
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        (host_of(authority), path.to_string())
    } else if let Some((authority, path)) = scp_like(url) {
        (host_of(authority), path.to_string())
    } else {
        return local(url);
    };
    let mut path = path.replace('\\', "/");
    loop {
        let before = path.len();
        path = path.trim_end_matches('/').to_string();
        if let Some(p) = path.strip_suffix(".git") {
            path = p.to_string();
        }
        if path.len() == before {
            break;
        }
    }
    let mut collapsed = String::with_capacity(path.len());
    for c in path.chars() {
        if !(c == '/' && collapsed.ends_with('/')) {
            collapsed.push(c);
        }
    }
    let out = format!("{host}/{}", collapsed.trim_start_matches('/'));
    let out = out.trim_end_matches('/').to_string();
    (!out.is_empty()).then_some(out)
}

/// A local path or `file://` URL: verbatim, trailing separators trimmed (a
/// bare `/` stays).
fn local(url: &str) -> Option<String> {
    let trimmed = url.trim_end_matches(['/', '\\']);
    let out = if trimmed.is_empty() || trimmed.ends_with(':') {
        // `/`, `C:\`, `file:///`: keep one separator.
        &url[..trimmed.len() + 1]
    } else {
        trimmed
    };
    Some(out.to_string())
}

/// `[user@]host:path` (git's scp syntax): a `:` before any `/`, and not a
/// Windows drive letter (`C:\repo`).
fn scp_like(url: &str) -> Option<(&str, &str)> {
    let colon = url.find(':')?;
    if url[..colon].contains('/') || colon <= 1 {
        return None;
    }
    Some((&url[..colon], &url[colon + 1..]))
}

/// `user:pass@Host:2222` -> `host`.
fn host_of(authority: &str) -> String {
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(rest) = host.strip_prefix('[') {
        // `[::1]:22`
        rest.split_once(']').map_or(rest, |(h, _)| h)
    } else {
        host.split_once(':').map_or(host, |(h, _)| h)
    };
    host.to_ascii_lowercase()
}

/// The remote a project is keyed by: `origin`, else the first remote. Raw
/// URL (may carry credentials: never store or log it unredacted).
pub async fn url(repo: &Path) -> Option<String> {
    let names = git::git(repo).run(&["remote"]).await.ok()?;
    let names: Vec<&str> = names
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let name = names
        .iter()
        .find(|n| **n == "origin")
        .or_else(|| names.first())?;
    let url = git::git(repo)
        .run(&["remote", "get-url", "--", name])
        .await
        .ok()?;
    let url = url.trim();
    (!url.is_empty()).then(|| url.to_string())
}

/// [`url`], normalized.
pub async fn normalized(repo: &Path) -> Option<String> {
    normalize(&url(repo).await?)
}

#[cfg(test)]
mod tests {
    use super::normalize;

    #[test]
    fn normalizes_remote_urls() {
        let same = "github.com/owner/repo";
        for url in [
            "git@github.com:owner/repo.git",
            "git@GitHub.com:owner/repo",
            "github.com:owner/repo.git/",
            "ssh://git@github.com/owner/repo.git",
            "ssh://git@github.com:22/owner/repo",
            "https://github.com/owner/repo",
            "https://github.com/owner/repo.git",
            "https://github.com/owner/repo/",
            "https://github.com/owner/repo.git/",
            "HTTPS://GITHUB.COM/owner/repo",
            "https://user:token@github.com/owner/repo.git",
            "http://github.com:443//owner//repo",
            "git://github.com/owner/repo.git",
            "  https://github.com/owner/repo  ",
        ] {
            assert_eq!(normalize(url).as_deref(), Some(same), "{url}");
        }
        // Path case is kept: not every forge folds it.
        assert_eq!(
            normalize("https://gitlab.example.com/Group/Repo.git").as_deref(),
            Some("gitlab.example.com/Group/Repo")
        );
        assert_eq!(
            normalize("ssh://git@[::1]:2222/o/r.git").as_deref(),
            Some("::1/o/r")
        );
        // Local paths stay verbatim, trailing separators trimmed.
        for (url, want) in [
            ("/tmp/x/origin.git", "/tmp/x/origin.git"),
            ("/srv/git/r.git/", "/srv/git/r.git"),
            ("/srv//git/R.git//", "/srv//git/R.git"),
            ("file:///srv/git/r.git", "file:///srv/git/r.git"),
            ("file:///srv/git/r/", "file:///srv/git/r"),
            ("../r.git", "../r.git"),
            (r"C:\code\r.git\", r"C:\code\r.git"),
            ("/", "/"),
        ] {
            assert_eq!(normalize(url).as_deref(), Some(want), "{url}");
        }
        assert_eq!(normalize(""), None);
        assert_eq!(normalize("   "), None);
        assert_ne!(
            normalize("git@github.com:owner/repo"),
            normalize("git@github.com:owner/other")
        );
    }
}
