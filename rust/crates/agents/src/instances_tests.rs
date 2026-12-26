use std::path::{Path, PathBuf};

use paseo_core::config::Config;
use paseo_core::db::Db;
use serde_json::json;

use super::*;
use crate::providers::{Catalog, Choice};

/// The real hooks over a user folder that does not exist, and without the Keychain: no test may
/// reach this machine's logins.
fn test_hooks(base: &str) -> Option<Arc<dyn InstanceHooks>> {
    let nowhere = PathBuf::from("/nonexistent-paseo-test-home");
    match base {
        "claude" => Some(Arc::new(ClaudeHooks::new(nowhere, None))),
        "codex" => Some(Arc::new(CodexHooks::new(nowhere))),
        _ => None,
    }
}

struct Host {
    dir: tempfile::TempDir,
    ctx: Ctx,
    providers: Arc<Providers>,
}

fn open(dir: &Path) -> anyhow::Result<(Ctx, Arc<Providers>)> {
    let ctx = Ctx::with_db(Config::load(dir)?, Db::open(&dir.join("test.db"))?)?;
    let providers = Arc::new(Providers::load_with(&ctx, test_hooks)?);
    Ok((ctx, providers))
}

impl Host {
    /// `claude` and `codex` run a command every machine has, natively.
    fn new(config: &str) -> anyhow::Result<Self> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                "[agents.providers.claude]\ncommand = '/bin/sh'\nadapter = 'native'\n\
                 env = {{ SHARED = 'base', OWN = 'base' }}\n\
                 [agents.providers.codex]\ncommand = '/bin/sh'\nadapter = 'native'\n{config}"
            ),
        )?;
        let (ctx, providers) = open(dir.path())?;
        Ok(Self {
            dir,
            ctx,
            providers,
        })
    }

    fn restart(&mut self) -> anyhow::Result<()> {
        (self.ctx, self.providers) = open(self.dir.path())?;
        Ok(())
    }

    async fn patch(&self, patch: Value) -> ApiResult<BTreeSet<String>> {
        let patch = serde_json::from_value(patch).map_err(internal)?;
        let (gone, removals) = self.providers.patch_accounts(&self.ctx, patch).await?;
        run_removals(removals).await;
        Ok(gone)
    }

    async fn account(&self, id: &str) -> Option<AccountInfo> {
        let list = self.providers.account_list().await.providers;
        list.into_iter().find(|account| account.id == id)
    }

    async fn config_error(&self, id: &str) -> Option<String> {
        let list = self.providers.list().await;
        list.into_iter().find(|p| p.id == id)?.config_error
    }

    async fn set_secret(
        &self,
        provider: &str,
        key: &str,
        value: Option<&str>,
    ) -> AccountSecretsResult {
        let secrets = BTreeMap::from([(key.to_owned(), value.map(str::to_owned))]);
        let params = AccountSecretsParams {
            provider: provider.into(),
            secrets,
        };
        self.providers.set_account_secrets(params).await.unwrap()
    }

    fn folder(&self, id: &str) -> PathBuf {
        self.dir.path().join("providers").join(id)
    }
}

fn message<T>(result: ApiResult<T>) -> String {
    result.err().map(|error| error.message).unwrap_or_default()
}

#[tokio::test]
async fn an_account_starts_from_its_base_and_adds_its_own() -> anyhow::Result<()> {
    let host = Host::new(
        "[agents.providers.work]\nextends = 'claude'\nname = 'Work'\nargs = ['--x']\n\
         env = { OWN = 'work' }\n\
         [agents.providers.gateway]\nextends = 'codex'\nname = 'Gateway'\n\
         env = { OPENAI_BASE_URL = 'https://gw.example/v1', OPENAI_API_KEY = 'sk-gateway' }\n\
         [agents.providers.binary]\nextends = 'codex'\nname = 'Binary'\n\
         env = { CODEX_PATH = '/bin/ls' }\n",
    )?;

    let work = host.providers.launch("work").await?;
    assert_eq!(work.command, "/bin/sh");
    assert_eq!(work.args, ["--x"]);
    assert_eq!(work.adapter, host.providers.launch("claude").await?.adapter);
    assert_eq!(work.env["SHARED"], "base");
    assert_eq!(work.env["OWN"], "work");
    assert_eq!(host.providers.base("work"), "claude");
    assert_eq!(host.providers.base("claude"), "claude");

    // Codex reads no OPENAI_BASE_URL, so the endpoint goes in arguments, and the key does not.
    let gateway = host.providers.launch("gateway").await?;
    assert!(
        gateway
            .args
            .contains(&"model_provider=\"paseo:gateway\"".to_owned())
    );
    assert!(!format!("{:?}", gateway.args).contains("sk-gateway"));
    let codex = host.providers.launch("codex").await?;
    assert!(!format!("{:?}", codex.args).contains("model_provider"));

    assert_eq!(host.providers.launch("binary").await?.command, "/bin/ls");
    Ok(())
}

struct Acme;

impl paseo_plugin::ProviderPlugin for Acme {
    fn id(&self) -> &str {
        "acme"
    }
    fn name(&self) -> &str {
        "Acme"
    }
    fn launches(&self) -> Vec<paseo_plugin::ProviderLaunch> {
        vec![paseo_plugin::ProviderLaunch::new("acme", &[])]
    }
}

/// A mistake in one account must not keep the daemon from starting.
#[tokio::test]
async fn an_account_that_cannot_be_used_is_listed_with_the_reason() -> anyhow::Result<()> {
    let host = Host::new(
        "[agents.providers.lost]\nextends = 'nope'\nname = 'Lost'\n\
         [agents.providers.nested]\nextends = 'lost'\nname = 'Nested'\n\
         [agents.providers.odd]\nextends = 'claude'\nname = 'Odd'\nadapter = 'grpc'\n\
         [agents.providers.unnamed]\nextends = 'claude'\n\
         [agents.providers.acme]\nextends = 'claude'\nname = 'Taken'\n",
    )?;
    for (id, expected) in [
        ("lost", "extends unknown provider 'nope'"),
        ("nested", "extends unknown provider 'lost'"),
        ("odd", "unknown adapter \"grpc\""),
        ("unnamed", "needs a name"),
    ] {
        let error = host.config_error(id).await.unwrap_or_default();
        assert!(error.contains(expected), "{id}: {error}");
        assert!(message(host.providers.launch(id).await).contains(expected));
    }
    // A plugin enabled later takes its id over an account's.
    assert_eq!(host.providers.base("acme"), "claude");
    host.providers.set_plugins(&[Arc::new(Acme)])?;
    assert_eq!(host.providers.base("acme"), "acme");
    assert_eq!(host.config_error("claude").await, None);
    Ok(())
}

#[tokio::test]
async fn an_account_made_in_the_app_survives_a_restart_and_leaves_nothing_when_removed()
-> anyhow::Result<()> {
    let mut host = Host::new("")?;
    let toml = std::fs::read(host.dir.path().join("config.toml"))?;
    host.patch(json!({"providers": {"claude-work": {"extends": "claude", "name": " Work "}}}))
        .await?;
    let made = host.account("claude-work").await.unwrap();
    assert_eq!(
        (made.name.as_str(), made.extends.as_deref()),
        ("Work", Some("claude"))
    );
    assert!(made.removable && made.can_duplicate);
    assert!(!host.account("claude").await.unwrap().removable);

    host.patch(json!({"providers": {"claude-work": {
        "description": "Client",
        "instance_settings": {"configDir": {"mode": "managed"}, "apiKey": "sk-in-settings"},
    }}}))
    .await?;
    let launch = host.providers.launch("claude-work").await?;
    let folder = host.folder("claude-work");
    assert_eq!(launch.env["CLAUDE_CONFIG_DIR"], folder.to_string_lossy());
    assert!(folder.is_dir());

    host.restart()?;
    let account = host.account("claude-work").await.unwrap();
    assert_eq!(
        (account.name.as_str(), account.description.as_deref()),
        ("Work", Some("Client"))
    );
    assert_eq!(
        account.settings.unwrap().values.keys().collect::<Vec<_>>(),
        ["configDir"]
    );
    assert!(
        account
            .sign_in_command
            .unwrap()
            .contains(&*folder.to_string_lossy())
    );

    let modes = vec![Choice::new("plan", "Plan")];
    let models = vec![];
    host.providers
        .remember(&host.ctx, "claude-work", Catalog { models, modes })
        .await?;
    let off = BTreeMap::from([("claude-work".to_owned(), false)]);
    host.providers.set_enabled(&host.ctx, off).await?;
    let gone = host.patch(json!({"remove": ["claude-work"]})).await?;
    assert_eq!(gone, BTreeSet::from(["claude-work".to_owned()]));
    assert!(!folder.exists());
    host.restart()?;
    assert!(!host.providers.exists("claude-work"));

    // One made anew under the id starts clean.
    host.patch(json!({"providers": {"claude-work": {"extends": "claude", "name": "Again"}}}))
        .await?;
    assert!(host.providers.enabled("claude-work"));
    assert_eq!(host.providers.catalog("claude-work"), Catalog::default());
    assert_eq!(std::fs::read(host.dir.path().join("config.toml"))?, toml);
    Ok(())
}

#[tokio::test]
async fn a_patch_that_cannot_apply_changes_nothing() -> anyhow::Result<()> {
    let host = Host::new("[agents.providers.mine]\nextends = 'claude'\nname = 'Mine'\n")?;
    for (patch, expected) in [
        (
            json!({"providers": {"x": {"extends": "claude"}}}),
            "needs a name",
        ),
        (
            json!({"providers": {"X_1": {"extends": "claude", "name": "X"}}}),
            "lowercase",
        ),
        (
            json!({"providers": {"x": {"extends": "mine", "name": "X"}}}),
            "unknown provider 'mine'",
        ),
        (
            json!({"providers": {"x": {"name": "X"}}}),
            "unknown provider x",
        ),
        (
            json!({"providers": {"codex": {"extends": "claude", "name": "X"}}}),
            "already exists",
        ),
        (
            json!({"providers": {"mine": {"name": " "}}}),
            "needs a name",
        ),
        (json!({"remove": ["mine"]}), "not added in the app"),
        (json!({"remove": ["claude"]}), "not added in the app"),
        (json!({"remove": ["x"]}), "unknown provider x"),
    ] {
        let mut patch = patch;
        patch["providers"]["fine"] = json!({"extends": "claude", "name": "Fine"});
        let error = message(host.patch(patch.clone()).await);
        assert!(error.contains(expected), "{patch}: {error}");
        assert!(!host.providers.exists("fine"), "{patch}");
    }
    // One in config.toml can still be edited.
    host.patch(json!({"providers": {"mine": {"name": "Renamed"}}}))
        .await?;
    assert_eq!(host.account("mine").await.unwrap().name, "Renamed");
    Ok(())
}

#[tokio::test]
async fn a_secret_reaches_the_launch_and_nothing_that_is_returned() -> anyhow::Result<()> {
    let host = Host::new("")?;
    host.patch(json!({"providers": {"codex-api": {
        "extends": "codex", "name": "API",
        "instance_settings": {"credentialSource": "api_key"},
    }}}))
    .await?;
    assert!(
        host.config_error("codex-api")
            .await
            .unwrap()
            .contains("missing its API key")
    );
    assert!(!host.providers.account_launches().await[0].ready);

    let set = host
        .set_secret("codex-api", "apiKey", Some("sk-secret"))
        .await;
    assert_eq!(
        set.secret_status,
        BTreeMap::from([("apiKey".to_owned(), true)])
    );
    assert_eq!(host.config_error("codex-api").await, None);
    let launch = host.providers.launch("codex-api").await?;
    assert_eq!(launch.env["OPENAI_API_KEY"], "sk-secret");

    let launches = host.providers.account_launches().await;
    assert!(launches[0].ready && launches[0].env.contains_key("OPENAI_API_KEY"));
    for shown in [
        serde_json::to_string(&launches)?,
        serde_json::to_string(&host.providers.account_list().await)?,
        serde_json::to_string(&host.providers.list().await)?,
        serde_json::to_string(&set)?,
        format!("{:?}", launch.args),
    ] {
        assert!(!shown.contains("sk-secret"), "{shown}");
    }

    let cleared = host.set_secret("codex-api", "apiKey", None).await;
    assert!(!cleared.secret_status["apiKey"]);
    assert!(host.providers.launch("codex-api").await.is_err());
    Ok(())
}

/// An account that uses its base's folder has the same sessions, which must not be listed twice.
#[tokio::test]
async fn accounts_that_share_a_folder_share_its_sessions() -> anyhow::Result<()> {
    let host = Host::new(
        "[agents.providers.a-same]\nextends = 'claude'\nname = 'Same'\n\
         [agents.providers.own]\nextends = 'claude'\nname = 'Own'\n\
         instance_settings = { configDir = { mode = 'managed' } }\n",
    )?;
    let stores = host.providers.stores();
    assert_eq!(stores["a-same"], "a-same");
    assert_eq!(stores["claude"], "a-same");
    assert_eq!(stores["own"], "own");
    let off = BTreeMap::from([("a-same".to_owned(), false)]);
    host.providers.set_enabled(&host.ctx, off).await?;
    assert_eq!(host.providers.stores()["a-same"], "claude");
    Ok(())
}

/// TS "Provider lists follow your order, with duplicates after their original".
#[tokio::test]
async fn providers_are_listed_in_their_order_and_accounts_after_their_original()
-> anyhow::Result<()> {
    let account = |id: &str, base: &str, more: &str| {
        format!("[agents.providers.{id}]\nextends = '{base}'\nname = '{id}'\n{more}\n")
    };
    let listed = async |config: String| -> anyhow::Result<Vec<String>> {
        let host = Host::new(&config)?;
        let list = host.providers.list().await;
        Ok(list.into_iter().map(|p| p.id).collect())
    };
    let custom = "[agents.providers.aider]\ncommand = 'aider'\n";
    let accounts = account("a-codex", "codex", "") + &account("b-claude", "claude", "");
    assert_eq!(
        listed(format!(
            "{custom}{accounts}{}",
            account("c-claude", "claude", "")
        ))
        .await?,
        [
            "claude", "b-claude", "c-claude", "codex", "a-codex", "aider"
        ]
    );
    // An account with its own place leaves its original. Its siblings stay.
    // `Host::new` ends its own config inside codex's table.
    let placed = account("c-claude", "claude", "order = 1");
    assert_eq!(
        listed(format!("order = 0.5\n{custom}{accounts}{placed}")).await?,
        [
            "codex", "a-codex", "c-claude", "claude", "b-claude", "aider"
        ]
    );
    // One whose original is gone is still listed.
    assert_eq!(
        listed(account("lost", "nowhere", "")).await?,
        ["claude", "codex", "lost"]
    );
    Ok(())
}
