use super::*;
use paseo_core::config::Config;

fn request() -> Value {
    json!({"label":" Reader ","permissions":["workspace.read"]})
}

#[tokio::test]
async fn persistent_credentials_are_separate_from_device_tokens() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let config = Config::load(home.path())?;
    let ctx = Ctx::open(config.clone())?;
    init(&ctx).await?;
    let owner = Caller::client("owner");
    assert_eq!(status(&ctx).await?["enabled"], false);
    let issued = create(&ctx, &owner, request()).await?;
    let token = issued["token"].as_str().ok_or_else(invalid)?;
    assert_eq!(token.len(), 65);
    assert!(ctx.auth.verify(token).await?.is_none());
    assert!(authenticate(&ctx, token).await.is_err());
    configure(
        &ctx,
        &owner,
        json!({"enabled":true,"publicUrl":"https://app.example/"}),
    )
    .await?;
    drop(ctx);

    let ctx = Ctx::open(config)?;
    init(&ctx).await?;
    assert_eq!(status(&ctx).await?["mcpUrls"][0], "https://app.example/mcp");
    let caller = authenticate(&ctx, token).await?;
    assert_eq!(
        caller.grants(),
        Some(PermissionSet::of(&[Permission::WorkspaceRead]))
    );
    let records = list(&ctx).await?;
    assert_eq!(records[0]["label"], "Reader");
    assert!(records[0]["lastUsedAt"].is_string());
    assert!(records[0].get("token").is_none());
    authenticate(&ctx, token).await?;
    assert_eq!(records, list(&ctx).await?);
    let mut oauth = request();
    oauth["redirectHost"] = json!("client.example");
    let issued_oauth = create_oauth(&ctx, &owner, oauth).await?;
    let oauth_token = issued_oauth["token"].as_str().ok_or_else(invalid)?;
    assert!(authenticate(&ctx, oauth_token).await.is_err());
    configure(
        &ctx,
        &owner,
        json!({"auth":{"bearerTokens":false,"oauth":true}}),
    )
    .await?;
    assert!(authenticate(&ctx, token).await.is_err());
    authenticate(&ctx, oauth_token).await?;
    assert!(anonymous(&ctx).await.is_err());
    configure(&ctx, &owner, json!({"auth":{"bearerTokens":true}})).await?;
    let params = json!({"credentialId":issued["credential"]["id"]});
    assert_eq!(revoke(&ctx, params.clone()).await?["revoked"], true);
    assert_eq!(revoke(&ctx, params).await?["revoked"], false);
    assert!(authenticate(&ctx, token).await.is_err());
    Ok(())
}

#[tokio::test]
async fn revoking_the_grantor_ends_token_and_open_access() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let ctx = Ctx::open(Config::load(home.path())?)?;
    init(&ctx).await?;
    let held = PermissionSet::of(&[
        Permission::AccessManage,
        Permission::WorkspaceRead,
        Permission::TunnelManage,
    ]);
    let account_id = ctx.auth.create_account("limited", held).await?;
    let caller = Caller::Client {
        name: "admin".into(),
        account_id: account_id.clone(),
        grants: Some(PermissionSet::ALL),
    };
    let wide = json!({"label":"Writer","permissions":["workspace.write"]});
    assert!(create(&ctx, &caller, wide).await.is_err());
    assert!(
        configure(
            &ctx,
            &caller,
            json!({"auth":{"defaultPermissions":["workspace.write"]}})
        )
        .await
        .is_err()
    );
    configure(
        &ctx,
        &caller,
        json!({"enabled":true,"auth":{"defaultPermissions":["workspace.read"]}}),
    )
    .await?;
    let issued = create(&ctx, &caller, request()).await?;
    let token = issued["token"].as_str().ok_or_else(invalid)?;
    authenticate(&ctx, token).await?;
    configure(&ctx, &caller, json!({"auth":{"bearerTokens":false}})).await?;
    assert_eq!(
        anonymous(&ctx).await?.grants(),
        Some(PermissionSet::of(&[Permission::WorkspaceRead]))
    );
    ctx.auth.revoke_account(&account_id).await?;
    assert!(anonymous(&ctx).await.is_err());
    configure(
        &ctx,
        &Caller::Internal,
        json!({"auth":{"bearerTokens":true}}),
    )
    .await?;
    assert!(authenticate(&ctx, token).await.is_err());
    Ok(())
}

#[tokio::test]
async fn invalid_permissions_expiry_and_public_origins_fail_closed() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let ctx = Ctx::open(Config::load(home.path())?)?;
    init(&ctx).await?;
    let owner = Caller::client("owner");
    for bad in [
        "http://public.example",
        "https://user@app.example",
        "https://app.example/mcp",
        "https://app.example/?key=secret",
    ] {
        assert!(
            configure(&ctx, &owner, json!({"publicUrl":bad}))
                .await
                .is_err()
        );
    }
    configure(
        &ctx,
        &owner,
        json!({"enabled":true,"publicUrl":"http://[::1]:8888"}),
    )
    .await?;
    let mut expired = request();
    expired["expiresAt"] = json!("2000-01-01T00:00:00Z");
    assert!(create(&ctx, &owner, expired).await.is_err());
    let issued = create(&ctx, &owner, request()).await?;
    let token = issued["token"].as_str().ok_or_else(invalid)?;
    ctx.db
        .call(|c| {
            c.execute(
                "UPDATE mcp_server_credentials SET expires_at='2000-01-01T00:00:00Z'",
                [],
            )?;
            Ok(())
        })
        .await?;
    assert!(authenticate(&ctx, token).await.is_err());
    for data in ["invalid", r#"["workspace.read","future.permission"]"#] {
        ctx.db
            .call(move |c| {
                c.execute(
                    "UPDATE mcp_server_credentials SET expires_at=NULL,permissions_json=?",
                    [data],
                )?;
                Ok(())
            })
            .await?;
        assert!(authenticate(&ctx, token).await.is_err());
        assert!(list(&ctx).await?.is_empty());
    }
    Ok(())
}
