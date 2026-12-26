//! Which host a speech site's OpenAI `baseUrl` names (`protocol/src/speech/openai-endpoint.ts`).
//! The host's own OpenAI credentials and OpenAI's own models belong to api.openai.com only.

use url::Url;

fn parse(base_url: &str) -> Option<Url> {
    Url::parse(base_url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
}

fn trimmed(base_url: Option<&str>) -> Option<&str> {
    base_url.map(str::trim).filter(|url| !url.is_empty())
}

/// Whether requests go to OpenAI itself. No URL means OpenAI; one that cannot be read does not,
/// so it never gets the host's OpenAI key.
pub fn is_official(base_url: Option<&str>) -> bool {
    trimmed(base_url)
        .is_none_or(|url| parse(url).is_some_and(|url| url.host_str() == Some("api.openai.com")))
}

/// Whether both URLs reach the same server, so a key saved for one may be sent to the other.
pub fn same_origin(a: Option<&str>, b: Option<&str>) -> bool {
    let origin =
        |url| parse(trimmed(url).unwrap_or("https://api.openai.com")).map(|url| url.origin());
    matches!((origin(a), origin(b)), (Some(a), Some(b)) if a == b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_openais_own_host_is_official() {
        for url in [
            None,
            Some("  "),
            Some("https://api.openai.com/v1"),
            Some(" HTTPS://API.OpenAI.com "),
        ] {
            assert!(is_official(url), "{url:?}");
        }
        for url in [
            "http://localhost:8000/v1",
            "https://api.openai.com.evil.test/v1",
            "https://api.openai.com@evil.test/v1",
            "api.openai.com",
            "ftp://api.openai.com",
        ] {
            assert!(!is_official(Some(url)), "{url}");
        }
    }

    #[test]
    fn a_path_change_keeps_the_origin() {
        assert!(same_origin(None, Some("https://api.openai.com/v1")));
        assert!(same_origin(
            Some("http://a.test/v1"),
            Some("http://a.test/v2")
        ));
        assert!(!same_origin(Some("http://a.test"), Some("https://a.test")));
        assert!(!same_origin(Some("http://a.test"), None));
        assert!(!same_origin(Some("nonsense"), Some("nonsense")));
    }
}
