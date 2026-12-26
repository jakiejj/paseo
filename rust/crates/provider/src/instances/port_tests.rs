//! Ported from the port and removal parts of `provider-instances.test.ts`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::Notify;

use super::super::home::DirectoryMode;
use super::*;

/// Hooks with the TS suite's form: a directory, a sign-in choice, an endpoint and a key.
#[derive(Default)]
struct Hooks {
    resolves: AtomicUsize,
    prepares: AtomicUsize,
    fail_first: bool,
    cleanup_fails: bool,
    sign_in: Option<fn(&InstanceContext, &ResolvedInstance) -> Vec<String>>,
    /// Written to `login` in the managed directory by `prepare`.
    login: Option<&'static str>,
    pause_prepare: Option<Arc<Pause>>,
    pause_cleanup: Option<Arc<Pause>>,
    seen: Mutex<Vec<InstanceContext>>,
    cleaned: Mutex<Vec<Cleaned>>,
}

#[derive(Debug, PartialEq)]
struct Cleaned {
    secrets: BTreeMap<String, String>,
    managed: Option<String>,
    directories: Vec<String>,
    args: Vec<String>,
    directory_existed: bool,
}

#[derive(Default)]
struct Pause {
    entered: Notify,
    release: Notify,
}

impl Pause {
    async fn here(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }
}

#[async_trait]
impl InstanceHooks for Hooks {
    fn fields(&self) -> Vec<ConfigField> {
        vec![
            ConfigField::new(FieldKind::Directory, "config", "Config"),
            ConfigField::new(FieldKind::Select, "credentialSource", "Sign-in")
                .options(&[("login", "Login"), ("api_key", "API key")]),
            ConfigField::new(FieldKind::Text, "baseUrl", "Base URL"),
            ConfigField::new(FieldKind::Secret, "apiKey", "API key")
                .required()
                .visible_when("credentialSource", "api_key"),
        ]
    }

    fn parse_settings(&self, raw: &Map<String, Value>) -> Result<Map<String, Value>, String> {
        let mut out = raw.clone();
        let source = out.entry("credentialSource").or_insert(json!("login"));
        if source != "login" && source != "api_key" {
            return Err("credentialSource".into());
        }
        Ok(out)
    }

    async fn resolve(&self, ctx: &InstanceContext) -> InstanceResult<ResolvedInstance> {
        let call = self.resolves.fetch_add(1, Ordering::SeqCst);
        if self.fail_first && call == 0 {
            return Err(InstanceError::Failed("disk busy".into()));
        }
        lock(&self.seen).push(ctx.clone());
        let mut env = BTreeMap::from([("ADDED".into(), "hook".into())]);
        if let Some(key) = ctx.secrets.get("apiKey") {
            env.insert("KEY".into(), key.clone());
        }
        Ok(ResolvedInstance {
            env,
            unset_env: vec!["AMBIENT".into()],
            args: vec!["resolved".into()],
        })
    }

    async fn prepare(&self, ctx: &InstanceContext) -> InstanceResult<()> {
        self.prepares.fetch_add(1, Ordering::SeqCst);
        if let Some(pause) = &self.pause_prepare {
            pause.here().await;
        }
        if let (Some(login), Some(dir)) = (self.login, ctx.directories.get("config")) {
            std::fs::write(Path::new(&dir.path).join("login"), login)?;
        }
        Ok(())
    }

    async fn sign_in_command(
        &self,
        ctx: &InstanceContext,
        resolved: &ResolvedInstance,
    ) -> InstanceResult<Option<Vec<String>>> {
        Ok(self.sign_in.map(|build| build(ctx, resolved)))
    }

    async fn cleanup(
        &self,
        ctx: &InstanceContext,
        managed: Option<&str>,
        resolved: &ResolvedInstance,
    ) -> InstanceResult<()> {
        if let Some(pause) = &self.pause_cleanup {
            pause.here().await;
        }
        lock(&self.cleaned).push(Cleaned {
            secrets: ctx.secrets.clone(),
            managed: managed.map(str::to_owned),
            directories: ctx.directories.keys().cloned().collect(),
            args: resolved.args.clone(),
            directory_existed: managed.is_some_and(|dir| Path::new(dir).exists()),
        });
        if self.cleanup_fails {
            return Err(InstanceError::Failed("keychain locked".into()));
        }
        Ok(())
    }
}

struct Home {
    dir: TempDir,
    storage: Arc<InstanceStorage>,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let storage = InstanceStorage::new(dir.path());
        Self { dir, storage }
    }

    fn managed(&self) -> PathBuf {
        self.dir.path().join("providers/work")
    }

    fn port(&self, base: &str, settings: Value, hooks: &Arc<Hooks>) -> InstancePort {
        self.port_with_env(base, settings, &[], hooks)
    }

    fn port_with_env(
        &self,
        base: &str,
        settings: Value,
        env: &[(&str, &str)],
        hooks: &Arc<Hooks>,
    ) -> InstancePort {
        let hooks: Arc<dyn InstanceHooks> = hooks.clone();
        let env = env
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect();
        let settings = serde_json::from_value(settings).unwrap();
        InstancePort::new(
            "work",
            base,
            settings,
            env,
            Some(hooks),
            self.storage.clone(),
        )
        .unwrap()
    }

    fn saved(&self) -> Value {
        let file = self.dir.path().join("provider-secrets.json");
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
    }
}

fn key(value: Option<&str>) -> BTreeMap<String, Option<String>> {
    BTreeMap::from([("apiKey".into(), value.map(str::to_owned))])
}

fn is_configuration(error: &InstanceError, text: &str) -> bool {
    matches!(error, InstanceError::Configuration(message) if message.contains(text))
}

#[tokio::test]
async fn a_required_secret_gates_the_launch_until_it_is_stored() {
    let home = Home::new();
    let hooks = Arc::<Hooks>::default();
    let port = home.port("claude", json!({"credentialSource": "api_key"}), &hooks);
    let error = port.resolve_runtime().await.err().unwrap();
    assert!(is_configuration(&error, "is missing its API key. Add it"));
    // A rename keeps the port, so the name is read when the launch is refused.
    port.set_label("Work");
    let error = port.resolve_runtime().await.err().unwrap();
    assert!(is_configuration(&error, "Work is missing its API key."));
    assert_eq!(hooks.resolves.load(Ordering::SeqCst), 0);

    let status = port.set_secrets(&key(Some("sk-1"))).await.unwrap();
    assert_eq!(status, BTreeMap::from([("apiKey".into(), true)]));
    assert_eq!(
        port.resolve_runtime().await.ok().unwrap().env["KEY"],
        "sk-1"
    );
    port.set_secrets(&key(Some("sk-2"))).await.unwrap();
    assert_eq!(
        port.resolve_runtime().await.ok().unwrap().env["KEY"],
        "sk-2"
    );

    let status = port.set_secrets(&key(None)).await.unwrap();
    assert_eq!(status, BTreeMap::from([("apiKey".into(), false)]));
    let error = port.resolve_runtime().await.err().unwrap();
    assert!(is_configuration(&error, "Work is missing its API key."));

    // Cleanup then gets an empty result, and the resolve hook does not run.
    let resolves = hooks.resolves.load(Ordering::SeqCst);
    port.retire().unwrap().run().await.unwrap();
    assert_eq!(hooks.resolves.load(Ordering::SeqCst), resolves);
    assert!(lock(&hooks.cleaned)[0].args.is_empty());
}

#[tokio::test]
async fn hooks_see_chosen_directories_and_visible_secrets_only() {
    let home = Home::new();
    let hooks = Arc::<Hooks>::default();
    let state = home.storage.for_instance("work", "claude").unwrap();
    let mut stored = key(Some("sk-1"));
    stored.insert("stale".into(), Some("old".into()));
    state.set_secrets(&stored).await.unwrap();

    let hidden = home.port("claude", json!({}), &hooks);
    hidden.resolve_runtime().await.ok().unwrap();
    assert!(!home.managed().exists());
    let settings = json!({
        "config": {"mode": "managed"},
        "credentialSource": "api_key",
        "apiKey": "leak",
    });
    let shown = home.port("claude", settings, &hooks);
    shown.resolve_runtime().await.ok().unwrap();

    let seen = lock(&hooks.seen);
    assert!(seen[0].secrets.is_empty() && seen[0].directories.is_empty());
    assert_eq!(
        seen[1].secrets,
        BTreeMap::from([("apiKey".into(), "sk-1".into())])
    );
    assert!(!seen[1].settings.contains_key("apiKey"));
    let directory = &seen[1].directories["config"];
    assert_eq!(directory.mode, DirectoryMode::Managed);
    assert_eq!(Path::new(&directory.path), home.managed());
    assert!(home.managed().is_dir());
}

#[tokio::test]
async fn unknown_secret_keys_and_invalid_settings_are_refused() {
    let home = Home::new();
    let hooks = Arc::<Hooks>::default();
    let port = home.port("claude", json!({"credentialSource": "oauth"}), &hooks);
    for name in ["nope", "credentialSource"] {
        let update = BTreeMap::from([(name.to_owned(), Some("x".to_owned()))]);
        let error = port.set_secrets(&update).await.unwrap_err();
        assert!(error.to_string().contains(name));
    }
    let error = port.resolve_runtime().await.err().unwrap();
    assert!(is_configuration(
        &error,
        "has invalid settings: credentialSource"
    ));

    // A directory no launch could use is one the form can still repair.
    let port = home.port(
        "claude",
        json!({"config": {"mode": "custom", "path": " "}}),
        &hooks,
    );
    assert!(port.directories().is_empty());
    let error = port.resolve_runtime().await.err().unwrap();
    assert!(is_configuration(
        &error,
        "invalid directory setting \"config\""
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn resolves_once_however_many_callers_ask() {
    let home = Home::new();
    let hooks = Arc::<Hooks>::default();
    let port = home.port("claude", json!({"config": {"mode": "managed"}}), &hooks);
    let callers = (0..8).map(|_| {
        let port = port.clone();
        tokio::spawn(async move { port.resolve_runtime().await.is_ok() })
    });
    for caller in futures::future::join_all(callers).await {
        assert!(caller.unwrap());
    }
    assert_eq!(hooks.resolves.load(Ordering::SeqCst), 1);
    assert_eq!(hooks.prepares.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_failed_resolution_is_retried() {
    let home = Home::new();
    let hooks = Arc::new(Hooks {
        fail_first: true,
        ..Hooks::default()
    });
    let port = home.port("claude", json!({}), &hooks);
    let error = port.resolve_runtime().await.err().unwrap();
    assert_eq!(error.to_string(), "disk busy");
    assert!(port.resolve_runtime().await.is_ok());
}

#[tokio::test]
async fn a_launch_gets_the_hook_env_under_the_users_own() {
    let home = Home::new();
    let hooks = Arc::<Hooks>::default();
    let env = [("ADDED", "user"), ("EXPLICIT", "user")];
    let port = home.port_with_env("claude", json!({}), &env, &hooks);
    let runtime = port.resolve_runtime().await.ok().unwrap();
    assert_eq!(runtime.env["ADDED"], "user");
    assert_eq!(runtime.env["EXPLICIT"], "user");
    assert_eq!(runtime.unset_env, ["AMBIENT"]);
    assert_eq!(runtime.args, ["resolved"]);

    let bare = InstancePort::new(
        "proxy",
        "claude",
        Map::new(),
        BTreeMap::from([("URL".into(), "https://proxy".into())]),
        None,
        home.storage.clone(),
    )
    .unwrap();
    let runtime = bare.resolve_runtime().await.ok().unwrap();
    assert_eq!(runtime.env.len(), 1);
    assert!(runtime.unset_env.is_empty() && runtime.args.is_empty());
    assert!(bare.describe_settings().await.unwrap().is_none());
}

#[tokio::test]
async fn a_sign_in_command_never_carries_a_secret() {
    type Build = fn(&InstanceContext, &ResolvedInstance) -> Vec<String>;
    let cases: [(Build, Option<&str>); 4] = [
        (
            |_, r| vec!["tool".into(), r.args[0].clone()],
            Some("tool resolved"),
        ),
        (
            |c, _| vec!["tool".into(), c.secrets["apiKey"].clone()],
            None,
        ),
        (
            |c, _| vec![format!("KEY=x{}", c.secrets["apiKey"]), "tool".into()],
            None,
        ),
        // It would only change the user's terminal.
        (|_, _| vec!["TOOL_HOME=/work".into()], None),
    ];
    for (build, expected) in cases {
        let home = Home::new();
        let hooks = Arc::new(Hooks {
            sign_in: Some(build),
            ..Hooks::default()
        });
        let port = home.port("claude", json!({"credentialSource": "api_key"}), &hooks);
        port.set_secrets(&key(Some("sk-secret"))).await.unwrap();
        assert_eq!(port.sign_in_command().await.unwrap().as_deref(), expected);
    }
}

#[tokio::test]
async fn describes_settings_with_values_and_secret_presence_only() {
    let home = Home::new();
    let hooks = Arc::<Hooks>::default();
    let settings = json!({"credentialSource": "api_key", "baseUrl": "https://x", "apiKey": "leak"});
    let port = home.port("claude", settings, &hooks);
    port.set_secrets(&key(Some("sk-1"))).await.unwrap();
    let described = port.describe_settings().await.unwrap().unwrap();
    let text = serde_json::to_string(&described).unwrap();
    assert!(!text.contains("sk-1") && !text.contains("leak"), "{text}");
    assert_eq!(
        Value::Object(described.values),
        json!({"credentialSource": "api_key", "baseUrl": "https://x"})
    );
    assert_eq!(
        described.secret_status,
        BTreeMap::from([("apiKey".into(), true)])
    );
    assert_eq!(
        described.managed_dir_path.as_deref().map(Path::new),
        Some(home.managed().as_path())
    );
}

#[tokio::test]
async fn cleanup_runs_the_hook_before_the_files_go_and_reports_its_failure_after() {
    for cleanup_fails in [false, true] {
        let home = Home::new();
        let hooks = Arc::new(Hooks {
            cleanup_fails,
            ..Hooks::default()
        });
        let settings = json!({"config": {"mode": "managed"}, "credentialSource": "api_key"});
        let port = home.port("claude", settings, &hooks);
        port.set_secrets(&key(Some("sk-1"))).await.unwrap();
        port.resolve_runtime().await.ok().unwrap();
        let result = port.retire().unwrap().run().await;
        assert_eq!(result.is_err(), cleanup_fails);
        assert_eq!(
            *lock(&hooks.cleaned),
            [Cleaned {
                secrets: BTreeMap::from([("apiKey".into(), "sk-1".into())]),
                managed: Some(home.managed().to_string_lossy().into_owned()),
                directories: vec!["config".into()],
                args: vec!["resolved".into()],
                directory_existed: true,
            }]
        );
        assert!(!home.managed().exists());
        assert_eq!(home.saved()["instances"], json!({}));
        let error = port.resolve_runtime().await.err().unwrap();
        assert!(is_configuration(&error, "was removed"));
        assert!(!home.managed().exists());
    }
}

#[tokio::test]
async fn a_custom_directory_is_never_deleted_even_at_the_managed_location() {
    let home = Home::new();
    std::fs::create_dir_all(home.managed()).unwrap();
    let hooks = Arc::<Hooks>::default();
    let port = home.port(
        "claude",
        json!({"config": {"mode": "custom", "path": home.managed()}}),
        &hooks,
    );
    port.resolve_runtime().await.ok().unwrap();
    port.retire().unwrap().run().await.unwrap();
    assert!(home.managed().exists());
    assert_eq!(lock(&hooks.cleaned)[0].managed, None);
}

#[tokio::test]
async fn a_managed_directory_outlives_a_switch_to_custom_and_goes_with_the_instance() {
    let home = Home::new();
    let custom = home.dir.path().join("custom");
    std::fs::create_dir(&custom).unwrap();
    let hooks = Arc::<Hooks>::default();
    let managed = home.port("claude", json!({"config": {"mode": "managed"}}), &hooks);
    managed.resolve_runtime().await.ok().unwrap();
    let other = home.port(
        "claude",
        json!({"config": {"mode": "custom", "path": custom}}),
        &hooks,
    );
    other.resolve_runtime().await.ok().unwrap();
    assert!(home.managed().exists());
    other.retire().unwrap().run().await.unwrap();
    assert!(!home.managed().exists());
    assert!(custom.exists());
}

#[tokio::test]
async fn an_id_taken_over_by_another_provider_starts_clean() {
    let mut home = Home::new();
    let hooks = Arc::<Hooks>::default();
    let settings = json!({"config": {"mode": "managed"}});
    let claude = home.port("claude", settings.clone(), &hooks);
    claude.set_secrets(&key(Some("claude-key"))).await.unwrap();
    claude.resolve_runtime().await.ok().unwrap();
    std::fs::write(home.managed().join("login"), "claude-login").unwrap();
    home.storage = InstanceStorage::new(home.dir.path());

    let codex = home.port("codex", settings.clone(), &hooks);
    let described = codex.describe_settings().await.unwrap().unwrap();
    assert_eq!(
        described.secret_status,
        BTreeMap::from([("apiKey".into(), false)])
    );
    assert!(!home.managed().exists());

    // Removed before it was ever used, it does not hand the old state to its cleanup either.
    codex.set_secrets(&key(Some("codex-key"))).await.unwrap();
    home.storage = InstanceStorage::new(home.dir.path());
    let claude = home.port("claude", settings, &hooks);
    claude.retire().unwrap().run().await.unwrap();
    assert!(lock(&hooks.cleaned).is_empty());
    assert_eq!(home.saved()["owners"], json!({}));
}

#[tokio::test]
async fn a_replacement_waits_for_the_old_cleanup_and_keeps_its_own_key() {
    let home = Home::new();
    let pause = Arc::<Pause>::default();
    let hooks = Arc::new(Hooks {
        pause_cleanup: Some(pause.clone()),
        ..Hooks::default()
    });
    let old = home.port("claude", json!({}), &hooks);
    old.set_secrets(&key(Some("old"))).await.unwrap();
    let removing = tokio::spawn(old.retire().unwrap().run());
    pause.entered.notified().await;
    let new = home.port("claude", json!({}), &Arc::default());
    let saving = tokio::spawn(async move { new.set_secrets(&key(Some("new"))).await });
    tokio::task::yield_now().await;
    assert!(!saving.is_finished());
    pause.release.notify_one();
    removing.await.unwrap().unwrap();
    saving.await.unwrap().unwrap();
    assert_eq!(
        home.saved()["instances"],
        json!({"work": {"apiKey": "new"}})
    );
}

#[tokio::test]
async fn a_preparing_launch_finishes_before_removal_or_a_takeover() {
    for takeover in [false, true] {
        let home = Home::new();
        let pause = Arc::<Pause>::default();
        let hooks = Arc::new(Hooks {
            pause_prepare: Some(pause.clone()),
            login: Some("claude"),
            ..Hooks::default()
        });
        let settings = json!({"config": {"mode": "managed"}});
        let claude = home.port("claude", settings.clone(), &hooks);
        // The caller goes away; the preparation still counts.
        let launch = {
            let claude = claude.clone();
            tokio::spawn(async move { claude.resolve_runtime().await.is_ok() })
        };
        pause.entered.notified().await;
        launch.abort();
        let next = if takeover {
            let hooks = Arc::new(Hooks {
                login: Some("codex"),
                ..Hooks::default()
            });
            let codex = home.port("codex", settings, &hooks);
            tokio::spawn(async move { codex.resolve_runtime().await.map(drop) })
        } else {
            tokio::spawn(claude.retire().unwrap().run())
        };
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(home.managed().exists() && !next.is_finished());
        pause.release.notify_one();
        next.await.unwrap().unwrap();
        let login = std::fs::read_to_string(home.managed().join("login")).ok();
        assert_eq!(login.as_deref(), takeover.then_some("codex"));
    }
}

#[tokio::test]
async fn a_key_change_during_a_launch_is_what_the_launch_gets() {
    let home = Home::new();
    let pause = Arc::<Pause>::default();
    let hooks = Arc::new(Hooks {
        pause_prepare: Some(pause.clone()),
        ..Hooks::default()
    });
    let port = home.port("claude", json!({"credentialSource": "api_key"}), &hooks);
    port.set_secrets(&key(Some("old"))).await.unwrap();
    let launch = {
        let port = port.clone();
        tokio::spawn(async move { port.resolve_runtime().await })
    };
    pause.entered.notified().await;
    port.set_secrets(&key(Some("new"))).await.unwrap();
    pause.release.notify_one();
    pause.entered.notified().await;
    pause.release.notify_one();
    assert_eq!(launch.await.unwrap().ok().unwrap().env["KEY"], "new");
}

#[tokio::test]
async fn an_unused_port_does_not_displace_the_one_in_service() {
    let home = Home::new();
    let hooks = Arc::<Hooks>::default();
    let in_service = home.port("claude", json!({}), &hooks);
    in_service.resolve_runtime().await.ok().unwrap();
    let _rebuilt = home.port("claude", json!({}), &hooks);
    assert!(in_service.resolve_runtime().await.is_ok());
}
