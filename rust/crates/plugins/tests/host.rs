//! External plugin host against the real `paseo-fake-plugin` process.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use paseo_plugin::usage::{ScopeKind, UsageReport, UsageScope};
use paseo_plugins::config::PluginConfig;
use paseo_plugins::external::{CallError, External, Status, Timeouts};
use serde_json::{Value, json};

const FAKE: &str = env!("CARGO_BIN_EXE_paseo-fake-plugin");

fn spec(env: &[(&str, String)]) -> PluginConfig {
    PluginConfig {
        enabled: None,
        command: Some(FAKE.into()),
        args: Vec::new(),
        env: env
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect::<BTreeMap<_, _>>(),
    }
}

fn fast() -> Timeouts {
    Timeouts {
        initialize: Duration::from_secs(5),
        call: Duration::from_secs(5),
        idle: Duration::from_secs(600),
        backoff: vec![Duration::from_millis(200), Duration::from_millis(400)],
    }
}

fn scope() -> Value {
    serde_json::to_value(UsageScope {
        home: "/nonexistent".into(),
        env: BTreeMap::new(),
        launch: None,
        kind: ScopeKind::Global,
    })
    .unwrap_or_default()
}

fn fetch_params() -> Value {
    json!({"source": "fake-usage", "scope": scope(), "input": {"key": "a"}})
}

/// Wait until `needle` appears `times` times in the file.
async fn wait_for_n(path: &Path, needle: &str, times: usize) -> anyhow::Result<String> {
    for _ in 0..100 {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.matches(needle).count() >= times {
            return Ok(text);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("{needle:?} never reached {}", path.display())
}

async fn wait_for(path: &Path, needle: &str) -> anyhow::Result<String> {
    wait_for_n(path, needle, 1).await
}

#[tokio::test]
async fn starts_lazily_answers_and_logs_stderr() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let ext = External::new("fake", spec(&[]), dir.path(), fast());
    assert_eq!(ext.status(), Status::Stopped);
    assert!(ext.cached_meta().await.is_none());

    let meta = ext.meta().await?;
    assert_eq!(meta.info.name, "Fake plugin");
    assert_eq!(meta.contributes.usage_sources[0].id, "fake-usage");
    assert_eq!(ext.status(), Status::Ok);

    let report: UsageReport =
        serde_json::from_value(ext.call("usage.fetch", fetch_params()).await?)?;
    assert!(
        matches!(report, UsageReport::Available(r) if r.plan_label.as_deref() == Some("plan a"))
    );
    let accounts = ext
        .call(
            "usage.discover",
            json!({"source": "fake-usage", "scope": scope()}),
        )
        .await?;
    assert_eq!(accounts[0]["key"], "a");
    // A plugin error is a call error, not a failure of the plugin.
    let err = ext.call("nope", json!({})).await;
    assert!(
        matches!(err, Err(CallError::Rpc { code: -32601, .. })),
        "{err:?}"
    );
    assert_eq!(ext.status(), Status::Ok);

    let log = wait_for(&dir.path().join("fake.log"), "fetch a").await?;
    assert!(log.contains("fake plugin started"), "{log}");
    ext.stop().await;
    assert_eq!(ext.status(), Status::Stopped);
    Ok(())
}

#[tokio::test]
async fn call_timeout_fails_then_restarts_after_backoff() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let timeouts = Timeouts {
        call: Duration::from_millis(300),
        ..fast()
    };
    let ext = External::new(
        "fake",
        spec(&[("FAKE_FETCH_SLEEP_MS", "5000".into())]),
        dir.path(),
        timeouts,
    );
    let err = ext.call("usage.fetch", fetch_params()).await;
    assert!(matches!(err, Err(CallError::Timeout(_))), "{err:?}");
    assert!(matches!(ext.status(), Status::Failed(ref r) if r.contains("timed out")));
    // Within the backoff the plugin is not restarted.
    let err = ext
        .call(
            "usage.discover",
            json!({"source": "fake-usage", "scope": scope()}),
        )
        .await;
    assert!(
        matches!(err, Err(CallError::Failed(ref m)) if m.contains("retrying")),
        "{err:?}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    // After it, a new process answers.
    let accounts = ext
        .call(
            "usage.discover",
            json!({"source": "fake-usage", "scope": scope()}),
        )
        .await?;
    assert_eq!(accounts[0]["key"], "a");
    assert_eq!(ext.status(), Status::Ok);
    wait_for_n(&dir.path().join("fake.log"), "fake plugin started", 2).await?;
    ext.stop().await;
    Ok(())
}

#[tokio::test]
async fn crash_fails_pending_calls_and_restarts() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let crash = dir.path().join("crash");
    let ext = External::new(
        "fake",
        spec(&[("FAKE_CRASH_FILE", crash.display().to_string())]),
        dir.path(),
        fast(),
    );
    ext.meta().await?;
    std::fs::write(&crash, "")?;
    let err = ext.call("usage.fetch", fetch_params()).await;
    assert!(matches!(err, Err(CallError::Exited(_))), "{err:?}");
    // The reader records the exit right after failing the call.
    for _ in 0..50 {
        if matches!(ext.status(), Status::Failed(_)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        matches!(ext.status(), Status::Failed(ref r) if r.contains("exited")),
        "{:?}",
        ext.status()
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    let report: UsageReport =
        serde_json::from_value(ext.call("usage.fetch", fetch_params()).await?)?;
    assert!(matches!(report, UsageReport::Available(_)));
    ext.stop().await;
    Ok(())
}

#[tokio::test]
async fn initialize_timeout_and_bad_command_fail() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let timeouts = Timeouts {
        initialize: Duration::from_millis(300),
        ..fast()
    };
    let slow = External::new(
        "slow",
        spec(&[("FAKE_INIT_SLEEP_MS", "5000".into())]),
        dir.path(),
        timeouts,
    );
    let err = slow.meta().await;
    assert!(
        matches!(err, Err(CallError::Failed(ref m)) if m.contains("initialize timed out")),
        "{err:?}"
    );

    let missing = External::new(
        "missing",
        PluginConfig {
            command: Some("/nonexistent/plugin".into()),
            ..PluginConfig::default()
        },
        dir.path(),
        fast(),
    );
    let err = missing.meta().await;
    assert!(
        matches!(err, Err(CallError::Failed(ref m)) if m.contains("could not start")),
        "{err:?}"
    );
    assert!(matches!(missing.status(), Status::Failed(_)));
    Ok(())
}

#[tokio::test]
async fn idle_plugin_stops_and_starts_again() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let timeouts = Timeouts {
        idle: Duration::from_millis(100),
        ..fast()
    };
    let ext = External::new("fake", spec(&[]), dir.path(), timeouts);
    ext.meta().await?;
    ext.stop_if_idle().await;
    assert_eq!(ext.status(), Status::Ok);
    tokio::time::sleep(Duration::from_millis(150)).await;
    ext.stop_if_idle().await;
    assert_eq!(ext.status(), Status::Stopped);
    ext.call(
        "usage.discover",
        json!({"source": "fake-usage", "scope": scope()}),
    )
    .await?;
    assert_eq!(ext.status(), Status::Ok);
    ext.stop().await;
    Ok(())
}

#[tokio::test]
async fn archive_warning_external_plugin() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let ext = External::new("fake", spec(&[]), dir.path(), fast());
    let response = ext
        .call(
            "workspace.archive.before",
            json!({"workspace":{"id":"w","project_id":"p","cwd":"/repo","name":"repo"}}),
        )
        .await?;
    assert_eq!(response, json!({"warnings":[{"message":"w is live"}]}));
    ext.stop().await;
    Ok(())
}
