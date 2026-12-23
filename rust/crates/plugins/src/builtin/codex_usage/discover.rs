//! Which Codex logins a scope can see. Port of `globalRoutes`, `sessionRoutes` and
//! `shouldSuppressLocalCodexAuth`; the OpenCode, Pi and OMP routes are deferred past v1.

use std::collections::BTreeMap;
use std::path::Path;

use paseo_plugin::usage::{Launch, ScopeKind, UsageAccount, UsageScope};

use super::auth::{Input, Route, account_identity, read_auth};
use super::js::path_join;
use super::keyring::KeyringLogins;

type Env = BTreeMap<String, String>;

/// `env.NAME || ...`: unset and empty are the same.
fn var<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.get(name).map(String::as_str).filter(|v| !v.is_empty())
}

fn has_non_empty(env: &Env, name: &str) -> bool {
    env.get(name).is_some_and(|v| !v.trim().is_empty())
}

/// Flags that point Codex at a profile, endpoint or credentials other than the local store
/// (`CODEX_ISOLATING_FLAGS` in the TypeScript usage source).
const CODEX_ISOLATING_FLAGS: &[&str] = &[
    "-c",
    "--config",
    "-p",
    "--profile",
    "--oss",
    "--local-provider",
    "--remote",
    "--remote-auth-token-env",
    "--startup-sign-out",
];

/// Skip the local `auth.json` when Codex authenticates through `CODEX_API_KEY`,
/// `CODEX_ACCESS_TOKEN`, a custom `OPENAI_BASE_URL`, or a wrapper command. A plain
/// `OPENAI_API_KEY` does not count: Codex login never selects an account from it, so exporting it
/// in a shell must not hide a ChatGPT login. Custom `CODEX_HOME` profiles on the default binary
/// are unaffected.
fn should_suppress_local_codex_auth(env: &Env, launch: Option<&Launch>) -> bool {
    paseo_plugin::usage::is_wrapper_launch(launch, "codex", CODEX_ISOLATING_FLAGS)
        || has_non_empty(env, "CODEX_API_KEY")
        || has_non_empty(env, "CODEX_ACCESS_TOKEN")
        || has_non_empty(env, "OPENAI_BASE_URL")
}

/// The scope's environment with its launch's on top: a provider's launch carries its whole
/// environment, a configured-provider scope's own `env` only its locators.
fn launch_env(scope: &UsageScope) -> Env {
    let mut env = scope.env.clone();
    if let Some(launch) = &scope.launch {
        env.extend(launch.env.clone());
    }
    env
}

/// The login files a scope reads, and the home the Codex it launches would sign in from.
#[derive(Default)]
struct Routes {
    paths: Vec<String>,
    codex_home: Option<String>,
}

fn global_routes(scope: &UsageScope, home: &str) -> Routes {
    let launch = scope.launch.as_ref();
    let codex_env = launch_env(scope);
    let user_home = match launch {
        Some(_) => var(&codex_env, "HOME")
            .or_else(|| var(&codex_env, "USERPROFILE"))
            .unwrap_or(home),
        None => home,
    };
    // OpenCode (auth.json and opencode.db), Pi and OMP logins are deferred past v1.
    if should_suppress_local_codex_auth(&codex_env, launch) {
        return Routes::default();
    }
    let codex_home = codex_home(&codex_env, user_home);
    let mut paths = vec![
        path_join(&[&codex_home, "auth.json"]),
        path_join(&[user_home, ".codex", "auth.json"]),
    ];
    paths.dedup();
    Routes {
        paths,
        codex_home: Some(codex_home),
    }
}

fn codex_home(env: &Env, user_home: &str) -> String {
    match var(env, "CODEX_HOME") {
        Some(dir) => dir.to_owned(),
        None => path_join(&[user_home, ".codex"]),
    }
}

fn session_routes(scope: &UsageScope, provider: &str, home: &str) -> Routes {
    if provider != "codex" {
        // OpenCode, Pi and OMP sessions on `openai/*` models are deferred past v1.
        return Routes::default();
    }
    // A provider's launch carries its whole environment; the scope's is only locators.
    let launch = scope.launch.as_ref();
    let codex_env = launch_env(scope);
    let home = match launch {
        Some(_) => var(&codex_env, "HOME")
            .or_else(|| var(&codex_env, "USERPROFILE"))
            .unwrap_or(home),
        None => home,
    };
    if should_suppress_local_codex_auth(&codex_env, launch) {
        return Routes::default();
    }
    let codex_home = codex_home(&codex_env, home);
    Routes {
        paths: vec![path_join(&[&codex_home, "auth.json"])],
        codex_home: Some(codex_home),
    }
}

/// How this scope starts Codex. A launch carries the provider's whole environment.
fn keyring_launch(scope: &UsageScope) -> Launch {
    let mut launch = scope.launch.clone().unwrap_or_else(|| Launch {
        command: "codex".into(),
        args: Vec::new(),
        env: scope.env.clone(),
    });
    // The native adapter's command already ends in the subcommand the keyring lookup adds.
    if let Some(at) = launch.args.iter().position(|arg| arg == "app-server") {
        launch.args.truncate(at);
    }
    // Ask the Codex that agents run: without a configured command, `CODEX_PATH` selects it.
    if launch.command == "codex"
        && let Some(path) = var(&launch.env, "CODEX_PATH")
    {
        launch.command = path.to_owned();
    }
    launch
}

/// `auth.json` is Codex's default store. Without it the login may be in the keyring, which only
/// Codex reads.
async fn keyring_account(
    scope: &UsageScope,
    codex_home: &str,
    keyring: &KeyringLogins,
) -> Option<UsageAccount> {
    let home = Path::new(codex_home);
    if !home.exists() || home.join("auth.json").exists() {
        return None;
    }
    let offline = matches!(scope.kind, ScopeKind::Session { offline: true, .. });
    let login = keyring
        .find(codex_home, keyring_launch(scope), offline)
        .await?;
    let input = Input {
        route: Route::CodexAppServer {
            launch: login.launch,
            account_key: login.key.clone(),
        },
    };
    Some(account(login.key, login.label, &input))
}

fn account(key: String, label: Option<String>, input: &Input) -> UsageAccount {
    UsageAccount {
        key,
        label,
        harness: Some("Codex".into()),
        provider: Some("codex".into()),
        input: serde_json::to_value(input).unwrap_or_default(),
    }
}

pub async fn discover(scope: &UsageScope, keyring: Option<&KeyringLogins>) -> Vec<UsageAccount> {
    let default_home = scope.home.to_string_lossy();
    let Routes { paths, codex_home } = match &scope.kind {
        ScopeKind::Global => global_routes(scope, &default_home),
        ScopeKind::Session { provider, .. } => {
            let home = var(&scope.env, "HOME")
                .or_else(|| var(&scope.env, "USERPROFILE"))
                .unwrap_or(&default_home);
            session_routes(scope, provider, home)
        }
    };
    let mut present = Vec::new();
    if let (Some(keyring), Some(codex_home)) = (keyring, codex_home) {
        present.extend(keyring_account(scope, &codex_home, keyring).await);
    }
    for path in paths {
        let Some(auth) = read_auth(Path::new(&path)).await else {
            continue;
        };
        let input = Input::codex(path);
        let (key, label) = account_identity(&auth, &input);
        present.push(account(key, label, &input));
    }
    present
}

#[cfg(test)]
mod launch_flag_tests {
    use super::*;
    use paseo_plugin::usage::Launch;

    fn launch(args: &[&str]) -> Launch {
        Launch {
            command: "codex".into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            env: Default::default(),
        }
    }

    #[test]
    fn harmless_flags_keep_the_local_auth() {
        let env = Env::new();
        assert!(!should_suppress_local_codex_auth(
            &env,
            Some(&launch(&["--search"]))
        ));
    }

    #[test]
    fn an_isolating_flag_suppresses_the_local_auth() {
        let env = Env::new();
        assert!(should_suppress_local_codex_auth(
            &env,
            Some(&launch(&["-c", "model=x"]))
        ));
        assert!(should_suppress_local_codex_auth(
            &env,
            Some(&launch(&["--profile=work"]))
        ));
    }
}
