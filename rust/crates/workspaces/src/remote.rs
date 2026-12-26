use std::path::Path;

use paseo_jj::Jj;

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

fn local(url: &str) -> Option<String> {
    let trimmed = url.trim_end_matches(['/', '\\']);
    let out = if trimmed.is_empty() || trimmed.ends_with(':') {
        &url[..trimmed.len() + 1]
    } else {
        trimmed
    };
    Some(out.to_string())
}

fn scp_like(url: &str) -> Option<(&str, &str)> {
    let colon = url.find(':')?;
    if url[..colon].contains('/') || colon <= 1 {
        return None;
    }
    Some((&url[..colon], &url[colon + 1..]))
}

fn host_of(authority: &str) -> String {
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(rest) = host.strip_prefix('[') {
        rest.split_once(']').map_or(rest, |(h, _)| h)
    } else {
        host.split_once(':').map_or(host, |(h, _)| h)
    };
    host.to_ascii_lowercase()
}

const CASE_INSENSITIVE_HOSTS: &[&str] = &["github.com", "ssh.github.com"];

pub fn project_key(remote: &str) -> Option<String> {
    let lower = remote.to_ascii_lowercase();
    let local = lower.starts_with("file:")
        || remote.starts_with(['/', '\\', '.', '~'])
        || remote.contains('\\')
        || is_drive_path(remote)
        || lower.ends_with(".git");
    if local {
        return None;
    }
    let (host, path) = remote.split_once('/')?;
    if host.is_empty() || path.is_empty() || host != host.to_ascii_lowercase() {
        return None;
    }
    let path = if CASE_INSENSITIVE_HOSTS.contains(&host) {
        path.to_lowercase()
    } else {
        path.to_string()
    };
    Some(format!("remote:{host}/{path}"))
}

fn is_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

pub async fn url(jj: &Jj, repo: &Path) -> Option<String> {
    crate::repo::remote_url(jj, repo).await
}

pub async fn keys(jj: &Jj, repo: &Path) -> Vec<String> {
    let mut keys: Vec<String> = crate::repo::remote_list(jj, repo)
        .await
        .iter()
        .filter_map(|(_, url)| normalize(url))
        .filter_map(|n| project_key(&n))
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

pub async fn normalized(jj: &Jj, repo: &Path) -> Option<String> {
    normalize(&url(jj, repo).await?)
}

#[cfg(test)]
mod tests {
    use super::{normalize, project_key};

    #[test]
    fn project_keys_name_network_remotes_only() {
        let key = |url: &str| normalize(url).and_then(|r| project_key(&r));
        for (url, want) in [
            (
                "git@github.com:Owner/Repo.git",
                "remote:github.com/owner/repo",
            ),
            (
                "https://github.com/owner/repo",
                "remote:github.com/owner/repo",
            ),
            (
                "ssh://git@ssh.github.com:443/Owner/Repo",
                "remote:ssh.github.com/owner/repo",
            ),
        ] {
            assert_eq!(key(url).as_deref(), Some(want), "{url}");
        }
        assert_eq!(
            key("https://gitlab.example.com/Group/Repo.git").as_deref(),
            Some("remote:gitlab.example.com/Group/Repo")
        );
        assert_eq!(
            key("ssh://git@[::1]:2222/o/r.git").as_deref(),
            Some("remote:::1/o/r")
        );
        for url in [
            "/tmp/x/origin.git",
            "/srv/git/r",
            "file:///srv/git/r.git",
            "../r.git",
            "./r",
            "~/r",
            r"C:\code\r.git",
            "C:/code/r",
            "/",
        ] {
            assert_eq!(key(url), None, "{url}");
        }
    }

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
        assert_eq!(
            normalize("https://gitlab.example.com/Group/Repo.git").as_deref(),
            Some("gitlab.example.com/Group/Repo")
        );
        assert_eq!(
            normalize("ssh://git@[::1]:2222/o/r.git").as_deref(),
            Some("::1/o/r")
        );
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
