//! A scripted external plugin for tests, built on `paseo_plugin::serve`.
//!
//! One usage source `fake-usage` with accounts from `FAKE_ACCOUNTS` (comma-separated keys,
//! default `a`). Behaviour by env:
//! - `FAKE_INIT_SLEEP_MS`: sleep before serving (an `initialize` timeout).
//! - `FAKE_FETCH_SLEEP_MS`: each fetch sleeps this long.
//! - `FAKE_CRASH_FILE`: when this file exists, a fetch exits the process (code 3), deleting the file
//!   first so the restarted process works.
//! - `FAKE_COUNT_FILE`: each fetch appends a line here.
//!
//! It writes `fake plugin started pid=<pid>` to stderr on start and `fetch <key>` per fetch.

use std::sync::Arc;
use std::time::Duration;

use paseo_plugin::usage::{
    AvailableReport, UsageAccount, UsageReport, UsageScope, UsageSourceMeta, window_from_used_pct,
};
use paseo_plugin::{Plugin, PluginInfo, UsageSource};
use serde_json::{Value, json};

fn env_ms(name: &str) -> Option<Duration> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
}

struct Source;

#[paseo_plugin::async_trait]
impl UsageSource for Source {
    fn meta(&self) -> UsageSourceMeta {
        UsageSourceMeta {
            id: "fake-usage".into(),
            label: "Fake".into(),
            icon: None,
            provider: None,
            providers: Vec::new(),
            locator_env_keys: Vec::new(),
            refresh: Default::default(),
            cache_ttl_ms: None,
        }
    }

    async fn discover(&self, _scope: &UsageScope) -> anyhow::Result<Vec<UsageAccount>> {
        let keys = std::env::var("FAKE_ACCOUNTS").unwrap_or_else(|_| "a".into());
        Ok(keys
            .split(',')
            .filter(|k| !k.is_empty())
            .map(|k| UsageAccount {
                key: k.into(),
                label: Some(format!("Account {k}")),
                harness: None,
                provider: None,
                input: json!({ "key": k }),
            })
            .collect())
    }

    async fn fetch(&self, _scope: &UsageScope, input: &Value) -> UsageReport {
        let key = input["key"].as_str().unwrap_or_default().to_string();
        eprintln!("fetch {key}");
        if let Ok(path) = std::env::var("FAKE_COUNT_FILE") {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(f, "{key}");
            }
        }
        if let Ok(path) = std::env::var("FAKE_CRASH_FILE")
            && std::fs::remove_file(&path).is_ok()
        {
            std::process::exit(3);
        }
        if let Some(d) = env_ms("FAKE_FETCH_SLEEP_MS") {
            tokio::time::sleep(d).await;
        }
        UsageReport::Available(AvailableReport {
            plan_label: Some(format!("plan {key}")),
            windows: vec![window_from_used_pct("5h", "5 hours", Some(42.0), None)],
            ..Default::default()
        })
    }
}

struct Fake;

impl Plugin for Fake {
    fn workspace_archive_before(&self) -> Option<Arc<dyn paseo_plugin::ArchiveCheck>> {
        Some(Arc::new(Fake))
    }
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: "fake".into(),
            name: "Fake plugin".into(),
            version: "0.1.0".into(),
        }
    }
    fn usage_sources(&self) -> Vec<Arc<dyn UsageSource>> {
        vec![Arc::new(Source)]
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    eprintln!("fake plugin started pid={}", std::process::id());
    if let Some(d) = env_ms("FAKE_INIT_SLEEP_MS") {
        tokio::time::sleep(d).await;
    }
    paseo_plugin::serve(Arc::new(Fake)).await
}

#[paseo_plugin::async_trait]
impl paseo_plugin::ArchiveCheck for Fake {
    async fn check(
        &self,
        workspace: &paseo_plugin::ArchiveWorkspace,
    ) -> anyhow::Result<Vec<paseo_plugin::ArchiveWarning>> {
        Ok(vec![paseo_plugin::ArchiveWarning {
            message: format!("{} is live", workspace.id),
            code: None,
        }])
    }
}
