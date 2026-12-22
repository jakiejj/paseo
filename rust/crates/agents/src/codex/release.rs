//! Codex's non-Homebrew release channel.
use anyhow::{Result, anyhow};
use reqwest::Client;

pub(crate) async fn latest(client: &Client) -> Result<String> {
    let tag = latest_tag(
        client,
        "https://api.github.com/repos/openai/codex/releases/latest",
        "https://github.com/openai/codex/releases/latest",
    )
    .await?;
    Ok(tag.strip_prefix("rust-v").unwrap_or(&tag).to_owned())
}

async fn latest_tag(client: &Client, api: &str, page: &str) -> Result<String> {
    use reqwest::StatusCode;
    let response = client.get(api).send().await?;
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN
            && response
                .headers()
                .get("x-ratelimit-remaining")
                .is_some_and(|value| value == "0"))
    {
        drop(response);
        return redirect_tag(page).await;
    }
    anyhow::ensure!(status.is_success(), "{api} returned {}", status.as_u16());
    let data: serde_json::Value = response.json().await?;
    data["tag_name"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("{api} has no tag_name"))
}

// Inspect the redirect without fetching its destination. The installation lane
// applies a single deadline to the API request and this fallback together.
async fn redirect_tag(page: &str) -> Result<String> {
    let page = reqwest::Url::parse(page)?;
    let response = Client::builder()
        .user_agent("paseo")
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .head(page.clone())
        .send()
        .await?;
    let prefix = page.join("tag/")?;
    let target = response
        .headers()
        .get(reqwest::header::LOCATION)
        .filter(|_| response.status() == reqwest::StatusCode::FOUND)
        .and_then(|value| value.to_str().ok())
        .and_then(|location| page.join(location).ok())
        .filter(|url| url.origin() == prefix.origin() && url.path().starts_with(prefix.path()))
        .ok_or_else(|| anyhow!("{page} did not redirect to a release tag"))?;
    let encoded = &target.path()[prefix.path().len()..];
    let invalid = || anyhow!("{page} returned an invalid release tag");
    // percent_decode_str leaves malformed escapes intact, unlike decodeURIComponent.
    for (index, _) in encoded.match_indices('%') {
        if !encoded
            .as_bytes()
            .get(index + 1..index + 3)
            .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
        {
            return Err(invalid());
        }
    }
    let tag = percent_encoding::percent_decode_str(encoded)
        .decode_utf8()
        .map_err(|_| invalid())?;
    if tag.is_empty() || tag.contains('/') {
        return Err(invalid());
    }
    Ok(tag.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    const PAGE: &str = "/openai/codex/releases/latest";
    const TAG: &str = "/openai/codex/releases/tag/rust-v0.178.0";

    async fn lookup(status: u16, remaining: u8, location: &'static str) -> Result<String> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let mut stream = BufReader::new(socket);
                let mut request = String::new();
                stream.read_line(&mut request).await.unwrap();
                let mut header = String::new();
                loop {
                    header.clear();
                    if stream.read_line(&mut header).await.unwrap() == 0 || header == "\r\n" {
                        break;
                    }
                    assert!(!header.to_ascii_lowercase().starts_with("authorization:"));
                }
                let response = if request.starts_with("GET /api/latest ") {
                    format!(
                        "HTTP/1.1 {status} API\r\nX-RateLimit-Remaining: {remaining}\r\nConnection: close\r\n\r\n{{\"tag_name\":\"rust-v0.177.0\"}}"
                    )
                } else if request.starts_with(&format!("HEAD {PAGE} ")) {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n".to_owned()
                };
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = Client::builder().no_proxy().build()?;
        let result = latest_tag(
            &client,
            &format!("{origin}/api/latest"),
            &format!("{origin}{PAGE}"),
        )
        .await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn throttled_api_uses_the_public_tag() {
        assert_eq!(lookup(403, 0, TAG).await.unwrap(), "rust-v0.178.0");
        assert_eq!(lookup(429, 5, TAG).await.unwrap(), "rust-v0.178.0");
    }

    #[tokio::test]
    async fn last_successful_request_uses_the_api_tag() {
        assert_eq!(lookup(200, 0, TAG).await.unwrap(), "rust-v0.177.0");
    }

    #[tokio::test]
    async fn other_forbidden_responses_stay_errors() {
        assert!(
            lookup(403, 5, TAG)
                .await
                .unwrap_err()
                .to_string()
                .contains("returned 403")
        );
    }

    #[tokio::test]
    async fn rejects_another_repository() {
        let error = lookup(429, 0, "/other/repo/releases/tag/rust-v1.2.3")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("did not redirect"));
    }

    #[tokio::test]
    async fn rejects_another_origin() {
        let error = lookup(
            403,
            0,
            "https://example.org/openai/codex/releases/tag/rust-v1.2.3",
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("did not redirect"));
    }

    #[tokio::test]
    async fn decodes_one_nonempty_tag_component() {
        assert_eq!(
            lookup(429, 0, "/openai/codex/releases/tag/rust%2Dv1.2.3")
                .await
                .unwrap(),
            "rust-v1.2.3"
        );
        for tag in [
            "/openai/codex/releases/tag/",
            "/openai/codex/releases/tag/a%2Fb",
            "/openai/codex/releases/tag/%QQ",
        ] {
            assert!(
                lookup(429, 0, tag)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("invalid release tag")
            );
        }
    }
}
