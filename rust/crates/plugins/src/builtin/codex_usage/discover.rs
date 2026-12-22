//! Which `auth.json` files a scope can see. Port of `globalRoutes`, `sessionRoutes` and
//! `shouldSuppressLocalCodexAuth`; the OpenCode, Pi and OMP routes are deferred past v1.

use std::collections::BTreeMap;
use std::path::Path;

use paseo_plugin::usage::{Launch, ScopeKind, UsageAccount, UsageScope};

use super::auth::{Input, account_identity, read_auth};
use super::js::path_join;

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

fn global_routes(scope: &UsageScope, home: &str) -> Vec<Input> {
    let launch = scope.launch.as_ref();
    let codex_env = launch_env(scope);
    let codex_home = match launch {
        Some(_) => var(&codex_env, "HOME")
            .or_else(|| var(&codex_env, "USERPROFILE"))
            .unwrap_or(home),
        None => home,
    };
    let mut candidates = Vec::new();
    if !should_suppress_local_codex_auth(&codex_env, launch) {
        let mut paths = Vec::new();
        if let Some(codex_home_var) = var(&codex_env, "CODEX_HOME") {
            paths.push(path_join(&[codex_home_var, "auth.json"]));
        }
        paths.push(path_join(&[codex_home, ".codex", "auth.json"]));
        for path in paths {
            let input = Input::codex(path);
            if !candidates.contains(&input) {
                candidates.push(input);
            }
        }
    }
    // OpenCode (auth.json and opencode.db), Pi and OMP logins are deferred past v1.
    candidates
}

fn session_routes(scope: &UsageScope, provider: &str, home: &str) -> Vec<Input> {
    if provider != "codex" {
        // OpenCode, Pi and OMP sessions on `openai/*` models are deferred past v1.
        return Vec::new();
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
        return Vec::new();
    }
    let dir = match var(&codex_env, "CODEX_HOME") {
        Some(dir) => dir.to_owned(),
        None => path_join(&[home, ".codex"]),
    };
    vec![Input::codex(path_join(&[&dir, "auth.json"]))]
}

pub async fn discover(scope: &UsageScope) -> Vec<UsageAccount> {
    let default_home = scope.home.to_string_lossy();
    let candidates = match &scope.kind {
        ScopeKind::Global => global_routes(scope, &default_home),
        ScopeKind::Session { provider, .. } => {
            let home = var(&scope.env, "HOME")
                .or_else(|| var(&scope.env, "USERPROFILE"))
                .unwrap_or(&default_home);
            session_routes(scope, provider, home)
        }
    };
    let mut present = Vec::new();
    for input in candidates {
        let Some(auth) = read_auth(Path::new(&input.route.path)).await else {
            continue;
        };
        let (key, label) = account_identity(&auth, &input);
        present.push(UsageAccount {
            key,
            label,
            harness: Some("Codex".into()),
            provider: Some("codex".into()),
            input: serde_json::to_value(&input).unwrap_or_default(),
        });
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
