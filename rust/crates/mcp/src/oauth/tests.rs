use super::*;
use paseo_core::config::Config;
use reqwest::Client;

#[tokio::test]
async fn browser_approval_pkce_and_single_use_exchange() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let ctx = Ctx::open(Config::load(home.path())?)?;
    store::init(&ctx).await?;
    let owner = Caller::client("owner");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let router = routes(&ctx);
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let http = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?;
    let discovery = format!("{base}/.well-known/oauth-authorization-server");
    assert_eq!(http.get(&discovery).send().await?.status(), 404);
    store::configure(
        &ctx,
        &owner,
        json!({"enabled":true,"auth":{"oauth":true},"publicUrl":base}),
    )
    .await?;
    assert_eq!(
        http.get(&discovery)
            .header("host", "unknown.example")
            .send()
            .await?
            .status(),
        421
    );
    let metadata = http
        .get(&discovery)
        .header("x-forwarded-host", "unknown.example")
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(metadata["issuer"], base);
    let register = format!("{base}/oauth/register");
    for bad in [
        "http://example.org",
        "https://example.org/#",
        "https://user@example.org",
    ] {
        assert_eq!(
            http.post(&register)
                .json(&json!({"redirect_uris":[bad]}))
                .send()
                .await?
                .status(),
            400
        );
    }
    let client = http
        .post(&register)
        .json(&json!({"client_name":"<script>","redirect_uris":["http://localhost/cb"]}))
        .send()
        .await?
        .json::<Value>()
        .await?;
    let id = client["client_id"].as_str().expect("registered");
    let verifier = "~".repeat(43);
    let challenge = B64.encode(Sha256::digest(&verifier));
    let callback = "http://localhost:1234/cb";
    let authorize = |id: &str, redirect: &str| {
        http.get(format!("{base}/oauth/authorize")).query(&[
            ("client_id", id),
            ("redirect_uri", redirect),
            ("state", "hello"),
            ("response_type", "code"),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
        ])
    };
    for invalid in [
        authorize(&format!("{id}x"), callback),
        authorize(id, "https://example.org"),
    ] {
        let r = invalid.send().await?;
        assert_eq!(r.status(), 400);
        assert!(!r.headers().contains_key("location"));
    }
    for wrong in [true, false] {
        let r = authorize(id, callback).send().await?;
        assert_eq!(r.status(), 303);
        let url = format!("{base}{}", r.headers()["location"].to_str()?);
        let page = http.get(&url).send().await?;
        assert_eq!(page.headers()["referrer-policy"], "no-referrer");
        let page = page.text().await?;
        let waiting = approvals(&ctx).await;
        assert_eq!(waiting.len(), 1);
        assert!(
            page.contains(
                waiting[0]["verificationCode"]
                    .as_str()
                    .expect("verification")
            )
        );
        assert!(page.contains("&lt;script&gt;"));
        let decision = json!({"approvalId":waiting[0]["id"],"decision":"approve","permissions":["workspace.read"]});
        decide(&ctx, &owner, decision.clone()).await?;
        assert!(decide(&ctx, &owner, decision).await.is_err());
        let r = http.get(&url).send().await?;
        assert_eq!(http.get(&url).send().await?.status(), 410);
        let location = Url::parse(r.headers()["location"].to_str()?)?;
        let params = Params::parse(location.query().expect("redirect query").as_bytes());
        assert_eq!(params.one("state"), Some("hello"));
        assert_eq!(params.one("iss"), Some(base.as_str()));
        let code = params.one("code").expect("authorization code");
        let exchange = |v: &str| {
            http.post(format!("{base}/oauth/token")).form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", id),
                ("redirect_uri", callback),
                ("code_verifier", v),
            ])
        };
        let bad_verifier = "x".repeat(43);
        let result = exchange(if wrong { &bad_verifier } else { &verifier })
            .send()
            .await?
            .json::<Value>()
            .await?;
        if wrong {
            assert_eq!(result["error"], "invalid_grant");
        } else {
            let token = result["access_token"].as_str().expect("issued");
            store::authenticate(&ctx, token).await?;
            assert_eq!(
                store::list(&ctx).await?[0]["redirectHost"],
                "localhost:1234"
            );
        }
        assert_eq!(exchange(&verifier).send().await?.status(), 400);
    }
    let r = authorize(id, callback).send().await?;
    let waiting_url = format!("{base}{}", r.headers()["location"].to_str()?);
    let waiting = approvals(&ctx).await;
    decide(
        &ctx,
        &owner,
        json!({"approvalId":waiting[0]["id"],"decision":"deny"}),
    )
    .await?;
    let denial = http.get(waiting_url).send().await?;
    assert!(
        denial.headers()["location"]
            .to_str()?
            .contains("error=access_denied")
    );

    // Filling the queue must leave an owner a way to approve from the browser.
    for i in 0..20 {
        let r = authorize(id, &format!("http://localhost:{}/cb", 5000 + i))
            .send()
            .await?;
        assert_eq!(r.status(), 303);
    }
    assert_eq!(approvals(&ctx).await.len(), 20);
    let fallback = authorize(id, callback).send().await?;
    assert_eq!(fallback.status(), 200);
    assert!(fallback.text().await?.contains("approval code"));
    let mut code_url = authorize(id, callback).build()?.url().clone();
    code_url.set_path("/oauth/authorize/code");
    let code = create_code(&ctx, &owner, json!({"permissions":["workspace.read"]})).await?;
    for expected in [303, 400] {
        let r = http
            .post(code_url.clone())
            .form(&[("code", code["code"].as_str().expect("code"))])
            .send()
            .await?;
        assert_eq!(r.status(), expected);
    }
    clear(&ctx);
    assert!(approvals(&ctx).await.is_empty());
    ctx.db.with(|c| {
        c.execute("UPDATE mcp_server_oauth_keys SET signing_key='damaged'", [])?;
        Ok(())
    })?;
    assert_eq!(http.get(&discovery).send().await?.status(), 503);
    assert!(signing_key(&ctx).await.is_err());
    server.abort();
    Ok(())
}

#[test]
fn owner_codes_are_bounded_and_expire() -> anyhow::Result<()> {
    let mut s = SignIns::default();
    let grant = || Grant {
        caller: Caller::client("owner"),
        permissions: json!(["workspace.read"]),
    };
    for _ in 0..10 {
        let result = s.create_code(grant())?;
        let code = result["code"].as_str().expect("approval code");
        assert_eq!(code.len(), 11);
        assert_eq!(
            digest(&code.to_lowercase().replace('-', " ")),
            s.approvals.last().expect("saved").digest
        );
    }
    assert!(s.create_code(grant()).is_err());
    s.prune(Time::now_utc() + Duration::minutes(11));
    assert!(s.approvals.is_empty());
    Ok(())
}

#[test]
fn issuer_uses_known_hosts_and_configured_scheme() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut config = Config::load(home.path())?;
    config.server.https = true;
    config.server.listen = serde_json::from_value(json!("127.0.0.1:8123"))?;
    let ctx = Ctx::open(config)?;
    let mut h = HeaderMap::new();
    h.insert("host", "localhost:8123".parse()?);
    h.insert("x-forwarded-proto", "http".parse()?);
    h.insert("x-forwarded-host", "evil.example".parse()?);
    assert_eq!(
        issuer(&ctx, &h, None).as_deref(),
        Some("https://localhost:8123")
    );
    h.insert("x-forwarded-host", "good.example, evil.example".parse()?);
    let public = Some("https://good.example");
    assert_eq!(issuer(&ctx, &h, public).as_deref(), public);
    h.insert("host", "localhost:8124".parse()?);
    assert!(issuer(&ctx, &h, None).is_none());
    Ok(())
}
