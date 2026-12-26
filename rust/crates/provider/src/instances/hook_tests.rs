//! Ported from `providers/instance-hooks.test.ts` and `providers/{claude,codex}/instance-hooks.test.ts`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use paseo_core::lock;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::claude::{self, ClaudeHooks, Keychain, keychain_service};
use super::codex::{self, CodexHooks};
use super::{InstanceError, InstanceHooks, InstancePort, InstanceRuntime, InstanceStorage};

/// Records `security` calls and answers each with `exit`. The real Keychain is never touched.
#[derive(Clone)]
struct FakeKeychain {
    calls: Arc<Mutex<Vec<Vec<String>>>>,
    exit: i32,
}

#[async_trait]
impl Keychain for FakeKeychain {
    async fn security(&self, args: &[&str]) -> std::io::Result<Option<i32>> {
        lock(&self.calls).push(args.iter().map(|arg| (*arg).to_owned()).collect());
        Ok(Some(self.exit))
    }
}

struct Fixture {
    base: &'static str,
    dir: TempDir,
    storage: Arc<InstanceStorage>,
    keychain: Option<FakeKeychain>,
}

impl Fixture {
    fn new(base: &'static str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let storage = InstanceStorage::new(dir.path());
        Self {
            base,
            dir,
            storage,
            keychain: None,
        }
    }

    fn with_keychain(exit: i32) -> Self {
        let mut fixture = Self::new("claude");
        fixture.keychain = Some(FakeKeychain {
            calls: Arc::default(),
            exit,
        });
        fixture
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.keychain
            .as_ref()
            .map_or(vec![], |keychain| lock(&keychain.calls).clone())
    }

    fn user_home(&self) -> PathBuf {
        self.dir.path().join("user-home")
    }

    fn managed(&self) -> PathBuf {
        self.dir
            .path()
            .join(format!("providers/{}-work", self.base))
    }

    fn managed_text(&self) -> String {
        self.managed().to_string_lossy().into_owned()
    }

    fn port(&self, settings: Value, env: &[(&str, &str)]) -> InstancePort {
        let hooks: Arc<dyn InstanceHooks> = if self.base == "claude" {
            let keychain = self.keychain.clone().map(|k| Box::new(k) as _);
            Arc::new(ClaudeHooks::new(self.user_home(), keychain))
        } else {
            Arc::new(CodexHooks::new(self.user_home()))
        };
        let env = env
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect();
        InstancePort::new(
            &format!("{}-work", self.base),
            self.base,
            serde_json::from_value(settings).unwrap(),
            env,
            Some(hooks),
            self.storage.clone(),
        )
        .unwrap()
    }
}

async fn launch(port: &InstancePort) -> InstanceRuntime {
    port.resolve_runtime()
        .await
        .unwrap_or_else(|e| panic!("{e}"))
}

async fn error(port: &InstancePort) -> InstanceError {
    port.resolve_runtime().await.err().expect("no launch")
}

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}

fn secret(key: &str, value: &str) -> BTreeMap<String, Option<String>> {
    BTreeMap::from([(key.into(), Some(value.into()))])
}

fn unset(runtime: &InstanceRuntime) -> BTreeSet<&str> {
    runtime.unset_env.iter().map(String::as_str).collect()
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

struct Provider {
    base: &'static str,
    key: &'static str,
    prefix: &'static str,
    variable: &'static str,
    own_key: &'static str,
    ambient: BTreeSet<&'static str>,
    login: &'static str,
}

fn providers() -> [Provider; 2] {
    [
        Provider {
            base: "claude",
            key: "configDir",
            prefix: "ANTHROPIC",
            variable: "CLAUDE_CONFIG_DIR",
            own_key: "ANTHROPIC_AUTH_TOKEN",
            ambient: claude::AMBIENT_AUTH_ENV.into(),
            login: "claude auth login",
        },
        Provider {
            base: "codex",
            key: "codexHome",
            prefix: "OPENAI",
            variable: "CODEX_HOME",
            own_key: "OPENAI_API_KEY",
            ambient: codex::AMBIENT_AUTH_ENV.into(),
            login: "codex login",
        },
    ]
}

#[tokio::test]
async fn an_instance_with_nothing_configured_launches_with_the_ambient_environment() {
    for p in providers() {
        let fixture = Fixture::new(p.base);
        let port = fixture.port(json!({}), &[(p.own_key, "from-config")]);
        let runtime = launch(&port).await;
        assert_eq!(runtime.env, env(&[(p.own_key, "from-config")]));
        assert!(runtime.unset_env.is_empty() && runtime.args.is_empty());
        // The main account signs in with the plain command.
        assert_eq!(port.sign_in_command().await, Ok(Some(p.login.into())));
    }
}

#[tokio::test]
async fn an_instance_with_its_own_directory_is_cut_off_from_the_ambient_login() {
    for p in providers() {
        let fixture = Fixture::new(p.base);
        let port = fixture.port(json!({p.key: {"mode": "managed"}}), &[]);
        let runtime = launch(&port).await;
        assert_eq!(runtime.env, env(&[(p.variable, &fixture.managed_text())]));
        assert_eq!(unset(&runtime), p.ambient);
        assert!(runtime.args.is_empty());
        let line = port.sign_in_command().await.unwrap().unwrap();
        let assignment = format!("{}={}", p.variable, fixture.managed_text());
        assert!(
            line.contains(&assignment) && line.contains(p.login),
            "{line}"
        );
    }
}

#[tokio::test]
async fn a_custom_folder_is_neither_prepared_nor_deleted() {
    for p in providers() {
        let fixture = Fixture::new(p.base);
        let chosen = fixture.user_home();
        let settings = json!({
            p.key: {"mode": "custom", "path": chosen},
            "shareStaticConfig": true,
            "baseUrl": "https://gateway.test",
        });
        let port = fixture.port(settings, &[]);
        let runtime = launch(&port).await;
        assert_eq!(Path::new(&runtime.env[p.variable]), chosen);
        assert_eq!(
            runtime.env[&format!("{}_BASE_URL", p.prefix)],
            "https://gateway.test"
        );
        let line = port.sign_in_command().await.unwrap().unwrap();
        assert!(line.contains(&*chosen.to_string_lossy()));
        assert!(!chosen.exists());
        std::fs::create_dir(&chosen).unwrap();
        port.retire().unwrap().run().await.unwrap();
        assert!(chosen.exists() && !fixture.managed().exists());
    }
}

#[tokio::test]
async fn an_api_key_and_endpoint_work_with_every_folder() {
    for p in providers() {
        for mode in ["default", "managed", "custom"] {
            let fixture = Fixture::new(p.base);
            let mut settings =
                json!({"credentialSource": "api_key", "baseUrl": " https://gateway.test "});
            let home = match mode {
                "managed" => Some(fixture.managed()),
                "custom" => Some(fixture.user_home()),
                _ => None,
            };
            if home.is_some() {
                settings[p.key] = json!({"mode": mode, "path": fixture.user_home()});
            }
            let port = fixture.port(settings, &[]);
            assert!(
                error(&port)
                    .await
                    .to_string()
                    .contains("missing its API key")
            );
            port.set_secrets(&secret("apiKey", "sk-test"))
                .await
                .unwrap();
            let runtime = launch(&port).await;
            let api_key = format!("{}_API_KEY", p.prefix);
            let base_url = format!("{}_BASE_URL", p.prefix);
            assert_eq!(runtime.env[&api_key], "sk-test");
            assert_eq!(runtime.env[&base_url], "https://gateway.test");
            assert_eq!(runtime.env.get(p.variable).map(PathBuf::from), home);
            assert_eq!(unset(&runtime), p.ambient);
            assert!(!runtime.args.join(" ").contains("sk-test"));
            assert_eq!(port.sign_in_command().await, Ok(None));
            assert!(!fixture.user_home().exists());
        }
    }
}

#[tokio::test]
async fn a_home_in_the_instances_own_env_is_signed_in_to_and_left_as_is() {
    for p in providers() {
        let fixture = Fixture::new(p.base);
        std::fs::create_dir_all(fixture.user_home().join("skills")).unwrap();
        let chosen = fixture.dir.path().join("chosen-home");
        let text = chosen.to_string_lossy();
        let settings = json!({p.key: {"mode": "managed"}, "shareStaticConfig": true});
        let port = fixture.port(settings.clone(), &[(p.variable, &text)]);
        assert_eq!(launch(&port).await.env[p.variable], text);
        let line = port.sign_in_command().await.unwrap().unwrap();
        assert!(line.contains(&*text) && !line.contains(&fixture.managed_text()));
        assert!(!chosen.exists());
        assert!(entries(&fixture.managed()).is_empty());

        // Both CLIs read an empty value as unset, which is the user's main account.
        let blank = fixture.port(settings, &[(p.variable, "")]);
        assert!(error(&blank).await.to_string().contains(p.variable));
        blank.sign_in_command().await.unwrap_err();
    }
}

#[tokio::test]
async fn sharing_links_instructions_and_skills_never_state_or_credentials() {
    for p in providers() {
        for share in [false, true] {
            let fixture = Fixture::new(p.base);
            let user = fixture.user_home();
            for dir in [
                "skills", "commands", "agents", "rules", "projects", "sessions",
            ] {
                std::fs::create_dir_all(user.join(dir)).unwrap();
            }
            for file in [
                "CLAUDE.md",
                "AGENTS.md",
                "settings.json",
                ".credentials.json",
                "config.toml",
                "auth.json",
            ] {
                std::fs::write(user.join(file), file).unwrap();
            }
            let settings = json!({p.key: {"mode": "managed"}, "shareStaticConfig": share});
            launch(&fixture.port(settings, &[])).await;
            let expected: &[&str] = match (p.base, share) {
                ("claude", true) => &["CLAUDE.md", "agents", "commands", "rules", "skills"],
                ("claude", false) => &[],
                (_, true) => &["AGENTS.md", "config.toml", "rules", "skills"],
                (_, false) => &["config.toml"],
            };
            let found = entries(&fixture.managed());
            assert_eq!(found, expected);
            for entry in found {
                let link = fixture.managed().join(&entry).is_symlink();
                assert_eq!(link, entry != "config.toml", "{entry}");
            }
        }
    }
}

#[tokio::test]
async fn a_claude_login_store_follows_the_config_folder_unless_env_names_another() {
    let fixture = Fixture::new("claude");
    let managed = json!({"configDir": {"mode": "managed"}});
    let store = |line: Option<String>| {
        let line = line.unwrap();
        let (_, rest) = line.split_once("CLAUDE_SECURESTORAGE_CONFIG_DIR=").unwrap();
        rest.split(' ').next().unwrap().to_owned()
    };
    let port = fixture.port(managed.clone(), &[]);
    let line = port.sign_in_command().await.unwrap();
    assert_eq!(store(line), fixture.managed_text());
    let port = fixture.port(managed.clone(), &[("CLAUDE_CONFIG_DIR", "/chosen")]);
    assert_eq!(store(port.sign_in_command().await.unwrap()), "/chosen");
    let own = [("CLAUDE_SECURESTORAGE_CONFIG_DIR", "/store")];
    let port = fixture.port(managed.clone(), &own);
    assert_eq!(launch(&port).await.env[own[0].0], "/store");
    let line = port.sign_in_command().await.unwrap().unwrap();
    assert!(line.contains(&format!("CLAUDE_CONFIG_DIR={}", fixture.managed_text())));
    assert_eq!(store(Some(line)), "/store");
    let port = fixture.port(managed, &[(own[0].0, "")]);
    assert!(error(&port).await.to_string().contains(own[0].0));
}

#[tokio::test]
async fn a_claude_oauth_instance_launches_with_its_token_only() {
    let fixture = Fixture::new("claude");
    let port = fixture.port(json!({"credentialSource": "oauth_token"}), &[]);
    port.set_secrets(&secret("apiKey", "sk-left-over"))
        .await
        .unwrap();
    assert!(
        error(&port)
            .await
            .to_string()
            .contains("missing its OAuth token")
    );
    port.set_secrets(&secret("oauthToken", "sk-oauth"))
        .await
        .unwrap();
    let runtime = launch(&port).await;
    assert_eq!(runtime.env, env(&[("CLAUDE_CODE_OAUTH_TOKEN", "sk-oauth")]));
    assert_eq!(unset(&runtime), claude::AMBIENT_AUTH_ENV.into());
    assert_eq!(port.sign_in_command().await, Ok(None));
}

#[test]
fn a_keychain_item_is_named_after_the_composed_path() {
    assert_eq!(
        keychain_service("/Users/Jose\u{301}/.paseo/providers/claude-work"),
        "Claude Code-credentials-4f13ce40"
    );
}

#[tokio::test]
async fn removing_a_claude_instance_deletes_only_the_login_of_a_folder_paseo_made() {
    let managed = json!({"configDir": {"mode": "managed"}});
    let custom = json!({"configDir": {"mode": "custom", "path": "/user/claude"}});
    // What the instance launched with, what it was switched to, and whether a login is deleted.
    for (first, last, deleted) in [
        (managed.clone(), managed.clone(), true),
        (managed.clone(), json!({}), true),
        (managed.clone(), custom.clone(), true),
        (custom.clone(), custom, false),
        (json!({}), json!({}), false),
    ] {
        let fixture = Fixture::with_keychain(0);
        launch(&fixture.port(first, &[])).await;
        let port = fixture.port(last, &[]);
        launch(&port).await;
        port.retire().unwrap().run().await.unwrap();
        let expected = deleted.then(|| {
            let service = keychain_service(&fixture.managed_text());
            vec!["delete-generic-password".into(), "-s".into(), service]
        });
        assert_eq!(fixture.calls(), Vec::from_iter(expected));
        assert!(!fixture.managed().exists());
    }

    let fixture = Fixture::with_keychain(0);
    std::fs::create_dir_all(fixture.managed()).unwrap();
    let port = fixture.port(managed, &[]);
    error(&port).await;
    port.retire().unwrap().run().await.unwrap();
    assert!(fixture.calls().is_empty() && fixture.managed().exists());
}

#[tokio::test]
async fn a_missing_keychain_item_is_fine_and_a_refusal_is_reported() {
    for (exit, ok) in [(44, true), (51, false)] {
        let fixture = Fixture::with_keychain(exit);
        let port = fixture.port(json!({"configDir": {"mode": "managed"}}), &[]);
        launch(&port).await;
        let result = port.retire().unwrap().run().await;
        assert_eq!(result.is_ok(), ok, "{result:?}");
        assert!(result.is_ok() || result.unwrap_err().to_string().contains("security"));
        assert!(!fixture.managed().exists());
    }
}

#[tokio::test]
async fn a_managed_codex_home_keeps_its_login_in_a_file() {
    const FILE_STORE: &str = "cli_auth_credentials_store = \"file\"\n";
    let mine = "# mine\nmodel = \"gpt-5\"\n\n[projects.\"/work\"]\ntrust_level = \"trusted\"\n";
    let chosen = "model = \"gpt-5\"\ncli_auth_credentials_store = \"keyring\"\n";
    for (written, expected) in [
        (None, FILE_STORE.to_owned()),
        (
            Some(format!("\u{feff}{mine}")),
            format!("{FILE_STORE}{mine}"),
        ),
        (Some(chosen.to_owned()), chosen.to_owned()),
    ] {
        let fixture = Fixture::new("codex");
        let state = fixture.storage.for_instance("codex-work", "codex").unwrap();
        state.ensure_directory().await.unwrap();
        let file = fixture.managed().join("config.toml");
        if let Some(written) = written {
            std::fs::write(&file, written).unwrap();
        }
        for _ in 0..2 {
            launch(&fixture.port(json!({"codexHome": {"mode": "managed"}}), &[])).await;
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), expected);
    }
}

/// The `-c key=value` launch arguments as settings.
fn overrides(args: &[String]) -> BTreeMap<String, Value> {
    args.chunks(2)
        .map(|pair| {
            assert_eq!(pair[0], "-c");
            let (key, value) = pair[1].split_once('=').unwrap();
            (key.to_owned(), serde_json::from_str(value).unwrap())
        })
        .collect()
}

#[tokio::test]
async fn a_codex_api_key_instance_points_codex_at_its_key_and_endpoint() {
    for (setting, own, expected) in [
        (None, None, "https://api.openai.com/v1"),
        (
            Some("https://gateway.test/"),
            None,
            "https://gateway.test/v1",
        ),
        (
            Some("https://setting.test/v1"),
            Some("https://env.test/v1"),
            "https://env.test/v1",
        ),
    ] {
        let fixture = Fixture::new("codex");
        let mut settings = json!({"credentialSource": "api_key"});
        if let Some(url) = setting {
            settings["baseUrl"] = json!(url);
        }
        let own: Vec<_> = own
            .map(|url| ("OPENAI_BASE_URL", url))
            .into_iter()
            .collect();
        let port = fixture.port(settings, &own);
        port.set_secrets(&secret("apiKey", "sk")).await.unwrap();
        let provider = "model_providers.paseo:codex-work";
        assert_eq!(
            overrides(&launch(&port).await.args),
            BTreeMap::from([
                ("model_provider".to_owned(), json!("paseo:codex-work")),
                (format!("{provider}.name"), json!("OpenAI API key")),
                (format!("{provider}.base_url"), json!(expected)),
                (format!("{provider}.wire_api"), json!("responses")),
                (format!("{provider}.env_key"), json!("OPENAI_API_KEY")),
                (format!("{provider}.requires_openai_auth"), json!(false)),
            ])
        );
    }
}

// codex-app-server-agent.test.ts "custom provider config": Codex reads no `OPENAI_BASE_URL`.
#[test]
fn a_codex_endpoint_in_the_environment_becomes_a_model_provider() {
    let args = |env: &[(&str, &str)]| {
        let env = env.iter().map(|(k, v)| ((*k).into(), (*v).into()));
        codex::custom_provider_args("work", "Work", &env.collect())
    };
    assert!(args(&[]).is_empty());
    assert!(args(&[("OPENAI_BASE_URL", " "), ("OPENAI_API_KEY", "sk")]).is_empty());

    let own = overrides(&args(&[("OPENAI_BASE_URL", "https://relay.test/")]));
    assert_eq!(own["model_provider"], json!("paseo:work"));
    // The bare id too, which older threads were saved with.
    for key in ["paseo:work", "work"] {
        let field = |name: &str| own.get(&format!("model_providers.{key}.{name}")).cloned();
        assert_eq!(field("name"), Some(json!("Work")));
        assert_eq!(field("base_url"), Some(json!("https://relay.test/v1")));
        assert_eq!(field("env_key"), None);
    }
    let keyed = args(&[
        ("OPENAI_BASE_URL", "https://relay.test"),
        ("OPENAI_API_KEY", "sk-1"),
    ]);
    assert_eq!(
        overrides(&keyed)["model_providers.work.env_key"],
        json!("OPENAI_API_KEY")
    );
    assert!(!keyed.concat().contains("sk-1"));
}
