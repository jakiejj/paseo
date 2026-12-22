//! Translated from `plugins/codex-usage-source/server/{usage,stores}.test.ts` (the Codex CLI store
//! cases). HTTP goes to a local axum server standing in for chatgpt.com.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use base64::Engine as _;
use paseo_plugin::usage::{
    AvailableReport, BalanceUnit, Launch, ScopeKind, Tone, UsageAccount, UsageProblem, UsageReport,
    UsageScope, UsageSource, UsageWindow,
};
use serde_json::{Value, json};

use super::CodexUsage;
use super::auth::{Input, hash_account_key};

type Env<'a> = Vec<(&'a str, &'a str)>;
type Requests = Arc<Mutex<Vec<(String, HeaderMap)>>>;

struct Server {
    url: String,
    requests: Requests,
}

impl Server {
    fn requests(&self) -> Vec<(String, HeaderMap)> {
        self.requests.lock().expect("lock").clone()
    }
}

async fn serve(status: u16, body: impl Into<String>) -> Server {
    let requests: Requests = Arc::default();
    let body: String = body.into();
    let handler = move |State(requests): State<Requests>, request: Request| {
        let body = body.clone();
        async move {
            requests
                .lock()
                .expect("lock")
                .push((request.uri().path().to_owned(), request.headers().clone()));
            let status = StatusCode::from_u16(status).expect("status");
            (status, [("content-type", "application/json")], body).into_response()
        }
    };
    let router = axum::Router::new()
        .fallback(handler)
        .with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move { axum::serve(listener, router).await });
    Server { url, requests }
}

fn home() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

fn write_json(path: &Path, value: &Value) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, serde_json::to_string(value).expect("json")).expect("write");
}

fn write_auth(dir: &Path, access_token: &str, account_id: Option<&str>) {
    let mut tokens = json!({ "access_token": access_token });
    if let Some(account_id) = account_id {
        tokens["account_id"] = json!(account_id);
    }
    write_json(&dir.join("auth.json"), &json!({ "tokens": tokens }));
}

fn auth_path(dir: &Path) -> String {
    dir.join("auth.json").to_string_lossy().into_owned()
}

fn auth_input(dir: &Path) -> Value {
    json!({ "route": { "store": "codex", "path": auth_path(dir) } })
}

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn global(home: &Path, env_pairs: &[(&str, &str)], launch: Option<Launch>) -> UsageScope {
    UsageScope {
        home: home.to_path_buf(),
        env: env(env_pairs),
        launch,
        kind: ScopeKind::Global,
    }
}

fn session(
    default_home: &Path,
    provider: &str,
    env_pairs: &[(&str, &str)],
    launch: Option<Launch>,
) -> UsageScope {
    UsageScope {
        home: default_home.to_path_buf(),
        env: env(env_pairs),
        launch,
        kind: ScopeKind::Session {
            provider: provider.into(),
            model: None,
            offline: false,
        },
    }
}

fn launch(command: &str, args: &[&str], env_pairs: &[(&str, &str)]) -> Launch {
    Launch {
        command: command.into(),
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        env: env(env_pairs),
    }
}

async fn discover(scope: &UsageScope) -> Vec<UsageAccount> {
    CodexUsage::new("http://unused.invalid")
        .discover(scope)
        .await
        .expect("discover")
}

/// `accountFor`: the key and label discovery gives the CLI login in `dir`.
async fn account_for(dir: &Path) -> (String, Option<String>) {
    let dir_str = dir.to_string_lossy();
    let accounts = discover(&global(dir, &[("CODEX_HOME", &dir_str)], None)).await;
    let account = accounts
        .into_iter()
        .find(|a| a.input == auth_input(dir))
        .expect("Expected discovered login");
    (account.key, account.label)
}

async fn fetch_with(dir: &Path, server: &Server) -> UsageReport {
    let source = CodexUsage::new(&server.url);
    source
        .fetch(&global(dir, &[], None), &auth_input(dir))
        .await
}

/// Writes a default login in a fresh home and fetches `body`.
async fn fetch_body(body: Value) -> AvailableReport {
    let dir = home();
    write_auth(dir.path(), "fixture-supplied", None);
    let server = serve(200, body.to_string()).await;
    available(fetch_with(dir.path(), &server).await)
}

fn available(report: UsageReport) -> AvailableReport {
    match report {
        UsageReport::Available(report) => report,
        other => panic!("expected an available report, got {other:?}"),
    }
}

fn error(report: UsageReport) -> String {
    match report {
        UsageReport::Error { error, .. } => error,
        other => panic!("expected an error report, got {other:?}"),
    }
}

fn ids(windows: &[UsageWindow]) -> Vec<&str> {
    windows.iter().map(|w| w.id.as_str()).collect()
}

fn jwt(claims: &Value) -> String {
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    format!("header.{payload}.signature")
}

#[tokio::test]
async fn codex_explicit_route_reads_auth_and_preserves_the_usage_request() {
    let dir = home();
    write_auth(dir.path(), "fixture-default", Some("account-default"));
    let server = serve(
        200,
        json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": { "used_percent": 30, "limit_window_seconds": 18000, "reset_at": 1_700_000_000 }
            }
        })
        .to_string(),
    )
    .await;
    let report = available(fetch_with(dir.path(), &server).await);
    assert_eq!(report.plan_label.as_deref(), Some("plus"));
    assert_eq!(
        report.windows,
        vec![UsageWindow {
            id: "five_hour".into(),
            label: "5-hour".into(),
            short_label: Some("5h".into()),
            summary: true,
            used_pct: Some(30.0),
            remaining_pct: Some(70.0),
            resets_at: Some("2023-11-14T22:13:20.000Z".into()),
            duration_seconds: Some(18000),
            tone: Some(Tone::Ok),
            ..UsageWindow::default()
        }]
    );
    assert!(report.balances.is_empty() && report.details.is_empty());
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let (path, headers) = &requests[0];
    assert_eq!(path, "/backend-api/wham/usage");
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    assert_eq!(header("authorization"), Some("Bearer fixture-default"));
    assert_eq!(header("chatgpt-account-id"), Some("account-default"));
    assert_eq!(header("accept"), Some("application/json"));
    assert_eq!(
        header("user-agent"),
        Some("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)")
    );
}

#[tokio::test]
async fn codex_omits_the_account_header_without_an_account_id() {
    let dir = home();
    write_auth(dir.path(), "fixture-supplied", None);
    let server = serve(200, "{}").await;
    available(fetch_with(dir.path(), &server).await);
    let (_, headers) = &server.requests()[0];
    assert!(headers.get("chatgpt-account-id").is_none());
}

#[test]
fn codex_input_requires_a_route_and_rejects_raw_credentials() {
    for input in [
        json!({ "codexHome": "/unused" }),
        json!({ "accessToken": "unused" }),
        json!({ "accessToken": "unused", "accountId": "unused" }),
        json!({}),
        json!({ "route": { "store": "codex", "path": "" } }),
        json!({ "route": { "store": "codex", "path": "/a", "token": "x" } }),
    ] {
        assert!(Input::parse(&input).is_err(), "{input}");
    }
    assert!(Input::parse(&json!({ "route": { "store": "codex", "path": "/a" } })).is_ok());
    // Other stores are valid TS inputs but deferred here.
    let deferred = Input::parse(&json!({ "route": { "store": "pi", "path": "/a" } }));
    assert_eq!(
        deferred.expect_err("deferred"),
        "The pi login store is not supported yet"
    );
}

#[tokio::test]
async fn codex_discovery_returns_the_account_id_as_key() {
    let dir = home();
    write_auth(dir.path(), "fixture-supplied", Some("account-supplied"));
    assert_eq!(
        account_for(dir.path()).await,
        ("account-supplied".into(), None)
    );
}

#[tokio::test]
async fn codex_coerces_credit_balance_and_marks_a_96_percent_window_dangerous() {
    let report = fetch_body(json!({
        "rate_limit": {
            "primary_window": { "used_percent": 12, "limit_window_seconds": 18000 },
            "secondary_window": { "used_percent": 96, "limit_window_seconds": 604800 }
        },
        "credits": { "balance": "0" }
    }))
    .await;
    let tones: Vec<_> = report
        .windows
        .iter()
        .map(|w| (w.id.as_str(), w.tone))
        .collect();
    assert_eq!(
        tones,
        vec![
            ("five_hour", Some(Tone::Ok)),
            ("weekly", Some(Tone::Danger))
        ]
    );
    assert_eq!(report.balances.len(), 1);
    let balance = &report.balances[0];
    assert_eq!(
        (
            balance.id.as_str(),
            balance.label.as_str(),
            balance.remaining,
            balance.unit,
            balance.tone
        ),
        (
            "credits",
            "Credits",
            Some(0.0),
            BalanceUnit::Credits,
            Some(Tone::Danger)
        )
    );
    assert_eq!((balance.used, balance.limit), (None, None));
    assert_eq!(balance.short_label.as_deref(), Some("cr"));
}

#[tokio::test]
async fn codex_positive_credit_balance_is_ok() {
    let report = fetch_body(json!({ "credits": { "balance": 12.5 } })).await;
    assert_eq!(report.balances[0].remaining, Some(12.5));
    assert_eq!(report.balances[0].tone, Some(Tone::Ok));
    // A credits object without a balance is no balance.
    let report = fetch_body(json!({ "credits": {} })).await;
    assert!(report.balances.is_empty());
}

#[tokio::test]
async fn codex_reports_spend_alongside_prepaid_credits() {
    for (unit, id, expected) in [
        (" Credit ", "individual_limit_credits", BalanceUnit::Credits),
        ("credits", "individual_limit_credits", BalanceUnit::Credits),
        ("USD", "individual_limit_usd", BalanceUnit::Usd),
    ] {
        let report = fetch_body(json!({
            "credits": {"balance": 420},
            "spend_control": {"individual_limit": {
                "unit":unit, "used":"260", "limit":250, "used_percent":100, "reset_at":1795996800
            }}
        }))
        .await;
        assert_eq!(report.balances.len(), 2);
        assert_eq!(report.balances[0].short_label.as_deref(), Some("cr"));
        let spend = &report.balances[1];
        assert_eq!((spend.id.as_str(), spend.unit), (id, expected));
        assert_eq!(spend.short_label.as_deref(), Some("spend"));
        assert_eq!(
            (spend.used, spend.limit, spend.remaining),
            (Some(260.0), Some(250.0), Some(0.0))
        );
        assert_eq!(spend.tone, Some(Tone::Danger));
        assert!(spend.resets_at.is_none());
        assert!(report.windows[0].resets_at.is_some());
    }
}

#[tokio::test]
async fn codex_spend_ignores_unknown_units_and_unreadable_amounts() {
    for limit in [
        json!({"unit":"other", "used":2}),
        json!({"unit":true, "used":1}),
        json!({"unit":"usd", "used":null, "remaining":" ", "limit":"unknown"}),
    ] {
        let report = fetch_body(json!({"spend_control":{"individual_limit":limit}})).await;
        assert!(report.balances.is_empty());
    }
    let report = fetch_body(json!({"spend_control":{"individual_limit":{
        "unit":"credit","used":"2500","limit":"unlimited","remaining":4
    }}}))
    .await;
    let spend = &report.balances[0];
    assert_eq!(
        (spend.used, spend.limit, spend.remaining),
        (Some(2500.0), None, Some(4.0))
    );
}

#[tokio::test]
async fn codex_reports_enterprise_individual_spend_limit_percentage_and_reset() {
    let report = fetch_body(json!({
        "plan_type": "enterprise",
        "spend_control": {
            "individual_limit": { "used_percent": 5, "remaining_percent": 95, "reset_at": 1_795_996_800 }
        }
    }))
    .await;
    assert_eq!(report.plan_label.as_deref(), Some("enterprise"));
    assert_eq!(
        report.windows,
        vec![UsageWindow {
            id: "individual_limit".into(),
            label: "Individual spend limit".into(),
            summary: true,
            used_pct: Some(5.0),
            remaining_pct: Some(95.0),
            resets_at: Some("2026-11-30T00:00:00.000Z".into()),
            tone: Some(Tone::Ok),
            ..UsageWindow::default()
        }]
    );
}

#[tokio::test]
async fn codex_completes_individual_spending_percentages() {
    for (limit, used, remaining) in [
        (json!({ "used_percent": 5 }), 5.0, 95.0),
        (json!({ "remaining_percent": 95 }), 5.0, 95.0),
        (
            json!({ "used_percent": 5, "remaining_percent": 90 }),
            5.0,
            90.0,
        ),
        (json!({ "used_percent": 110 }), 110.0, 0.0),
    ] {
        let report = fetch_body(json!({ "spend_control": { "individual_limit": limit } })).await;
        assert_eq!(report.windows.len(), 1, "{limit}");
        let window = &report.windows[0];
        assert_eq!(window.id, "individual_limit");
        assert_eq!(
            (window.used_pct, window.remaining_pct),
            (Some(used), Some(remaining)),
            "{limit}"
        );
    }
}

#[tokio::test]
async fn codex_omits_individual_spend_limit_without_a_percentage() {
    let report = fetch_body(
        json!({ "spend_control": { "individual_limit": { "reset_at": 1_795_996_800 } } }),
    )
    .await;
    assert!(report.windows.is_empty());
    let report = fetch_body(json!({ "spend_control": { "individual_limit": null } })).await;
    assert!(report.windows.is_empty());
}

#[tokio::test]
async fn codex_summarizes_session_and_weekly_windows_not_code_review() {
    let report = fetch_body(json!({
        "rate_limit": {
            "primary_window": { "used_percent": 12, "limit_window_seconds": 18000 },
            "secondary_window": { "used_percent": 40, "limit_window_seconds": 604800 }
        },
        "code_review_rate_limit": { "primary_window": { "used_percent": 5 } }
    }))
    .await;
    let summary: Vec<_> = report
        .windows
        .iter()
        .map(|w| (w.id.as_str(), w.summary))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("five_hour", true),
            ("weekly", true),
            ("code_review:unknown_primary", false)
        ]
    );
}

#[tokio::test]
async fn codex_html_usage_body_is_an_error() {
    let dir = home();
    write_auth(dir.path(), "fixture-supplied", None);
    let server = serve(200, "  <html>Login</html>").await;
    assert_eq!(
        error(fetch_with(dir.path(), &server).await),
        "Codex usage API returned HTML"
    );
}

#[tokio::test]
async fn codex_other_failures_are_errors() {
    let dir = home();
    write_auth(dir.path(), "fixture-supplied", None);
    let server = serve(500, "{}").await;
    assert_eq!(
        error(fetch_with(dir.path(), &server).await),
        "Codex usage API returned 500"
    );
    for body in [
        "not json",
        "null",
        r#"{"plan_type": null}"#,
        r#"{"rate_limit": {"primary_window": {"used_percent": "abc"}}}"#,
        r#"{"additional_rate_limits": {}}"#,
        r#"{"rate_limit": {"primary_window": {"used_percent": 1, "reset_at": 1e13}}}"#,
    ] {
        let server = serve(200, body).await;
        let message = error(fetch_with(dir.path(), &server).await);
        assert!(!message.is_empty(), "{body}");
    }
    // The store vanished between discovery and fetch.
    std::fs::remove_file(dir.path().join("auth.json")).expect("rm");
    let server = serve(200, "{}").await;
    assert_eq!(
        error(fetch_with(dir.path(), &server).await),
        "Codex login store no longer exists"
    );
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn codex_401_leaves_auth_json_unchanged_and_makes_no_refresh_request() {
    let dir = home();
    let before = json!({
        "OPENAI_API_KEY": null,
        "tokens": {
            "id_token": "fixture-id",
            "access_token": "fixture-stale",
            "refresh_token": "fixture-refresh",
            "account_id": "fixture-account"
        },
        "last_refresh": "2026-07-04T20:35:00Z"
    })
    .to_string();
    std::fs::write(dir.path().join("auth.json"), &before).expect("write");
    let server = serve(401, "").await;
    let report = fetch_with(dir.path(), &server).await;
    assert!(matches!(report, UsageReport::Unavailable { .. }));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "/backend-api/wham/usage");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("auth.json")).expect("read"),
        before
    );
}

#[tokio::test]
async fn codex_auth_account_claim_survives_token_rotation() {
    let dir = home();
    let token = |suffix: &str| {
        jwt(
            &json!({ "https://api.openai.com/auth": { "chatgpt_account_id": "work-id" }, "suffix": suffix }),
        )
    };
    write_auth(dir.path(), &token("first"), None);
    assert_eq!(account_for(dir.path()).await, ("work-id".into(), None));
    write_auth(dir.path(), &token("second"), None);
    assert_eq!(account_for(dir.path()).await, ("work-id".into(), None));
    write_auth(dir.path(), "opaque-token", None);
    let (key, label) = account_for(dir.path()).await;
    assert_eq!(label, None);
    assert_eq!(key.len(), 64);
    assert!(key.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
    // `hashAccountKey(JSON.stringify(route))`, key order included.
    let route = format!(
        r#"{{"store":"codex","path":{}}}"#,
        serde_json::to_string(&auth_path(dir.path())).expect("json")
    );
    assert_eq!(key, hash_account_key(&route));
}

#[tokio::test]
async fn codex_account_claims_fall_back_in_ts_order() {
    let dir = home();
    // A top-level access claim, then the id_token's auth claim.
    let access = jwt(&json!({ "chatgpt_account_id": "top-level" }));
    write_json(
        &dir.path().join("auth.json"),
        &json!({ "tokens": { "access_token": access } }),
    );
    assert_eq!(account_for(dir.path()).await.0, "top-level");
    let id = jwt(&json!({ "https://api.openai.com/auth": { "chatgpt_account_id": "from-id" } }));
    write_json(
        &dir.path().join("auth.json"),
        &json!({ "tokens": { "access_token": "opaque", "id_token": id } }),
    );
    assert_eq!(account_for(dir.path()).await.0, "from-id");
    // The access token's profile email wins over its plain email and the id token's.
    let access = jwt(&json!({
        "https://api.openai.com/profile": { "email": "profile@example.test" },
        "email": "plain@example.test"
    }));
    let id = jwt(&json!({ "email": "id@example.test" }));
    write_json(
        &dir.path().join("auth.json"),
        &json!({ "tokens": { "access_token": access, "account_id": "a", "id_token": id } }),
    );
    assert_eq!(
        account_for(dir.path()).await,
        ("a".into(), Some("profile@example.test".into()))
    );
    // Empty claims are ignored; padded base64 still decodes.
    let payload = base64::engine::general_purpose::URL_SAFE
        .encode(json!({ "email": "", "chatgpt_account_id": "padded" }).to_string());
    write_json(
        &dir.path().join("auth.json"),
        &json!({ "tokens": { "access_token": format!("h.{payload}.s") } }),
    );
    assert_eq!(account_for(dir.path()).await, ("padded".into(), None));
}

#[tokio::test]
async fn codex_discovery_reads_an_email_label_from_the_id_token() {
    let dir = home();
    let id_token = jwt(&json!({ "email": "id-owner@example.test" }));
    write_json(
        &dir.path().join("auth.json"),
        &json!({ "tokens": { "account_id": "account-id", "access_token": "opaque-token", "id_token": id_token } }),
    );
    assert_eq!(
        account_for(dir.path()).await,
        ("account-id".into(), Some("id-owner@example.test".into()))
    );
}

#[tokio::test]
async fn codex_discovers_no_accounts_in_an_empty_home_or_unrelated_files() {
    let dir = home();
    assert!(discover(&global(dir.path(), &[], None)).await.is_empty());
    std::fs::write(dir.path().join("unrelated.json"), "{}").expect("write");
    assert!(discover(&global(dir.path(), &[], None)).await.is_empty());
}

#[tokio::test]
async fn codex_malformed_stores_are_not_logins() {
    let dir = home();
    let codex = dir.path().join(".codex");
    for contents in [
        "not json",
        "[]",
        r#"{"tokens": null}"#,
        r#"{"tokens": {}}"#,
        r#"{"tokens": {"access_token": ""}}"#,
        r#"{"tokens": {"access_token": 5}}"#,
        r#"{"tokens": {"access_token": "t", "account_id": null}}"#,
    ] {
        std::fs::create_dir_all(&codex).expect("mkdir");
        std::fs::write(codex.join("auth.json"), contents).expect("write");
        assert!(
            discover(&global(dir.path(), &[], None)).await.is_empty(),
            "{contents}"
        );
    }
}

#[tokio::test]
async fn codex_reports_a_rejected_login_for_401_and_403() {
    for status in [401u16, 403] {
        let dir = home();
        write_auth(dir.path(), "fixture-supplied", None);
        let server = serve(status, "").await;
        assert_eq!(
            fetch_with(dir.path(), &server).await,
            UsageReport::Unavailable {
                problem: UsageProblem::Rejected {
                    status,
                    refreshed_by: Some("codex".into())
                }
            }
        );
    }
}

// Issue #4165: the primary slot contains the only weekly window.
#[tokio::test]
async fn codex_names_a_seven_day_only_primary_window_from_its_reported_duration() {
    let report = fetch_body(json!({
        "rate_limit": {
            "primary_window": { "used_percent": 1, "limit_window_seconds": 604800 },
            "secondary_window": null
        }
    }))
    .await;
    assert_eq!(report.windows.len(), 1);
    let window = &report.windows[0];
    assert_eq!(
        (
            window.id.as_str(),
            window.label.as_str(),
            window.short_label.as_deref(),
            window.used_pct
        ),
        ("weekly", "Weekly", Some("wk"), Some(1.0))
    );
}

#[tokio::test]
async fn codex_reports_every_named_additional_limit_with_its_own_duration_identity() {
    let report = fetch_body(json!({
        "additional_rate_limits": [
            {
                "limit_name": "GPT-5.3-Codex-Spark",
                "metered_feature": "codex_bengalfox",
                "rate_limit": {
                    "primary_window": { "used_percent": 0, "limit_window_seconds": 18000 },
                    "secondary_window": { "used_percent": 0, "limit_window_seconds": 604800 }
                }
            },
            {
                "limit_name": "Another limit",
                "metered_feature": "another",
                "rate_limit": { "primary_window": { "used_percent": 4, "limit_window_seconds": 7200 } }
            },
            // No identity: skipped.
            { "rate_limit": { "primary_window": { "used_percent": 9 } } },
            // Only a name, with characters encodeURIComponent escapes.
            { "limit_name": "Team quota/EU", "metered_feature": "", "rate_limit": { "primary_window": { "used_percent": 2, "limit_window_seconds": 90 } } },
            // A null rate limit contributes nothing.
            { "limit_name": "Idle", "rate_limit": null }
        ]
    }))
    .await;
    let names: Vec<_> = report
        .windows
        .iter()
        .map(|w| {
            (
                w.id.as_str(),
                w.label.as_str(),
                w.short_label.as_deref().unwrap_or("-"),
                w.summary,
            )
        })
        .collect();
    assert_eq!(
        names,
        vec![
            (
                "limit:codex_bengalfox:five_hour",
                "GPT-5.3-Codex-Spark · 5-hour",
                "GPT-5.3-Codex-Spark 5h",
                false
            ),
            (
                "limit:codex_bengalfox:weekly",
                "GPT-5.3-Codex-Spark · Weekly",
                "GPT-5.3-Codex-Spark wk",
                false
            ),
            (
                "limit:another:7200s",
                "Another limit · 2-hour",
                "Another limit 2h",
                false
            ),
            (
                "limit:Team%20quota%2FEU:90s",
                "Team quota/EU · 90-second",
                "Team quota/EU 90s",
                false
            ),
        ]
    );
    assert_eq!(report.windows[2].duration_seconds, Some(7200));
}

#[tokio::test]
async fn codex_duration_names_cover_every_unit() {
    let window = |seconds: Value| json!({ "rate_limit": { "primary_window": { "used_percent": 75, "limit_window_seconds": seconds } } });
    for (seconds, id, label, short, duration) in [
        (json!(86400), "86400s", "1-day", "1d", Some(86400)),
        (json!(172_800), "172800s", "2-day", "2d", Some(172_800)),
        (json!(120), "120s", "2-minute", "2m", Some(120)),
        (json!("3600"), "3600s", "1-hour", "1h", Some(3600)),
        (json!(1.5), "1.5s", "1.5-second", "1.5s", None),
    ] {
        let report = fetch_body(window(seconds.clone())).await;
        let w = &report.windows[0];
        assert_eq!(
            (
                w.id.as_str(),
                w.label.as_str(),
                w.short_label.as_deref(),
                w.duration_seconds
            ),
            (id, label, Some(short), duration),
            "{seconds}"
        );
        assert_eq!(w.tone, Some(Tone::Warning));
    }
}

/// The app pins "weekly" by window id; the id must not depend on which slot carries it.
#[tokio::test]
async fn codex_a_weekly_window_keeps_its_id_when_the_provider_moves_it_between_slots() {
    for primary_weekly in [false, true] {
        let weekly = json!({ "used_percent": 11, "limit_window_seconds": 604800 });
        let rate_limit = if primary_weekly {
            json!({ "primary_window": weekly, "secondary_window": null })
        } else {
            json!({ "primary_window": { "used_percent": 4, "limit_window_seconds": 18000 }, "secondary_window": weekly })
        };
        let report = fetch_body(json!({ "rate_limit": rate_limit })).await;
        let weekly: Vec<_> = report.windows.iter().filter(|w| w.id == "weekly").collect();
        assert_eq!(weekly.len(), 1);
        assert_eq!(weekly[0].used_pct, Some(11.0));
        assert_eq!(weekly[0].short_label.as_deref(), Some("wk"));
        assert!(!report.windows.iter().any(|w| w.id == "session"));
    }
}

#[tokio::test]
async fn codex_unknown_lengths_and_code_review_never_get_a_duration_from_their_slot() {
    let report = fetch_body(json!({
        "rate_limit": {
            "primary_window": { "used_percent": 11 },
            "secondary_window": { "used_percent": 22, "limit_window_seconds": null }
        },
        "code_review_rate_limit": {
            "primary_window": { "used_percent": 3, "limit_window_seconds": 604800 },
            "secondary_window": { "used_percent": 4, "limit_window_seconds": 18000 }
        }
    }))
    .await;
    let names: Vec<_> = report
        .windows
        .iter()
        .map(|w| {
            (
                w.id.as_str(),
                w.label.as_str(),
                w.short_label.as_deref(),
                w.duration_seconds,
            )
        })
        .collect();
    assert_eq!(
        names,
        vec![
            ("unknown_primary", "Primary limit", Some(""), None),
            ("unknown_secondary", "Secondary limit", Some(""), None),
            (
                "code_review:weekly",
                "Code review · Weekly",
                Some("Code review wk"),
                Some(604_800)
            ),
            (
                "code_review:five_hour",
                "Code review · 5-hour",
                Some("Code review 5h"),
                Some(18000)
            ),
        ]
    );
}

#[tokio::test]
async fn codex_zero_and_negative_lengths_are_unknown_and_missing_usage_is_default_tone() {
    let report = fetch_body(json!({
        "rate_limit": {
            "primary_window": { "limit_window_seconds": 0 },
            "secondary_window": { "used_percent": null, "limit_window_seconds": -60 }
        },
        "code_review_rate_limit": { "secondary_window": { "used_percent": 1 } }
    }))
    .await;
    assert_eq!(
        ids(&report.windows),
        vec![
            "unknown_primary",
            "unknown_secondary",
            "code_review:unknown_secondary"
        ]
    );
    let primary = &report.windows[0];
    assert_eq!(
        (primary.used_pct, primary.remaining_pct, primary.tone),
        (None, None, Some(Tone::Default))
    );
    assert_eq!(
        report.windows[2].short_label.as_deref(),
        Some("Code review")
    );
    // zod coerces an explicit null `used_percent` to 0.
    let secondary = &report.windows[1];
    assert_eq!(
        (secondary.used_pct, secondary.remaining_pct, secondary.tone),
        (Some(0.0), Some(100.0), Some(Tone::Ok))
    );
}

#[tokio::test]
async fn codex_window_tones_follow_the_shared_thresholds() {
    for (used, tone) in [
        (69.9, Tone::Ok),
        (70.0, Tone::Warning),
        (90.0, Tone::Warning),
        (90.1, Tone::Danger),
    ] {
        let report = fetch_body(json!({ "rate_limit": { "primary_window": { "used_percent": used, "limit_window_seconds": 18000 } } })).await;
        assert_eq!(report.windows[0].tone, Some(tone), "{used}");
    }
}

#[tokio::test]
async fn codex_report_serializes_like_the_ts_report() {
    let report = fetch_body(json!({
        "plan_type": "plus",
        "rate_limit": { "primary_window": { "used_percent": 30, "limit_window_seconds": 18000, "reset_at": 1_700_000_000 } }
    }))
    .await;
    assert_eq!(
        serde_json::to_value(UsageReport::Available(report)).expect("json"),
        json!({
            "status": "available",
            "plan_label": "plus",
            "windows": [{
                "id": "five_hour",
                "label": "5-hour",
                "short_label": "5h",
                "summary": true,
                "used_pct": 30.0,
                "remaining_pct": 70.0,
                "resets_at": "2023-11-14T22:13:20.000Z",
                "duration_seconds": 18000,
                "tone": "ok"
            }]
        })
    );
}

#[tokio::test]
async fn codex_session_discovery_isolates_codex_home_and_excludes_foreign_routes() {
    let dir = home();
    write_auth(dir.path(), "session-token", Some("session-account"));
    let home_str = dir.path().to_string_lossy().into_owned();
    let unused = PathBuf::from("/unused-default-home");
    let scope_env = [
        ("HOME", home_str.as_str()),
        ("CODEX_HOME", home_str.as_str()),
    ];
    let accounts = discover(&session(&unused, "codex", &scope_env, None)).await;
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].input, auth_input(dir.path()));
    assert_eq!(accounts[0].key, "session-account");
    assert_eq!(accounts[0].harness.as_deref(), Some("Codex"));
    assert_eq!(accounts[0].provider.as_deref(), Some("codex"));
    let proxied = [
        scope_env[0],
        scope_env[1],
        ("OPENAI_BASE_URL", "https://other.test"),
    ];
    assert!(
        discover(&session(&unused, "codex", &proxied, None))
            .await
            .is_empty()
    );
    assert!(
        discover(&session(&unused, "claude", &scope_env, None))
            .await
            .is_empty()
    );
    let missing = dir.path().join("missing").to_string_lossy().into_owned();
    assert!(
        discover(&session(
            &unused,
            "codex",
            &[("HOME", &home_str), ("CODEX_HOME", &missing)],
            None
        ))
        .await
        .is_empty()
    );
}

#[tokio::test]
async fn codex_session_without_codex_home_reads_home_dot_codex() {
    let dir = home();
    write_auth(&dir.path().join(".codex"), "t", Some("from-home"));
    let home_str = dir.path().to_string_lossy().into_owned();
    // HOME wins over the scope's default home, USERPROFILE is the next fallback.
    for env_pairs in [
        [("HOME", home_str.as_str())],
        [("USERPROFILE", home_str.as_str())],
    ] {
        let accounts = discover(&session(
            Path::new("/unused-default-home"),
            "codex",
            &env_pairs,
            None,
        ))
        .await;
        assert_eq!(ids_of(&accounts), vec!["from-home"]);
    }
    let accounts = discover(&session(dir.path(), "codex", &[], None)).await;
    assert_eq!(ids_of(&accounts), vec!["from-home"]);
}

fn ids_of(accounts: &[UsageAccount]) -> Vec<&str> {
    accounts.iter().map(|a| a.key.as_str()).collect()
}

// From stores.test.ts: "Codex and OpenCode discover accounts in preference order with XDG and
// CODEX_HOME", Codex part.
#[tokio::test]
async fn codex_global_discovery_prefers_codex_home_then_home_dot_codex() {
    let dir = home();
    let codex = dir.path().join("codex");
    write_auth(&codex, "fixture-codex", Some("same"));
    // Codex CLI never reads ~/.config/codex.
    write_auth(
        &dir.path().join(".config").join("codex"),
        "fixture-config",
        Some("same"),
    );
    write_auth(&dir.path().join(".codex"), "fixture-legacy", Some("same"));
    let codex_str = codex.to_string_lossy().into_owned();
    let accounts = discover(&global(dir.path(), &[("CODEX_HOME", &codex_str)], None)).await;
    let inputs: Vec<_> = accounts.iter().map(|a| a.input.clone()).collect();
    assert_eq!(
        inputs,
        vec![auth_input(&codex), auth_input(&dir.path().join(".codex"))]
    );
    assert!(accounts.iter().all(|a| a.key == "same"));
    // CODEX_HOME pointing at ~/.codex (trailing slash included) is one route.
    let dot_codex = format!("{}/.codex/", dir.path().to_string_lossy());
    let accounts = discover(&global(dir.path(), &[("CODEX_HOME", &dot_codex)], None)).await;
    assert_eq!(accounts.len(), 1);
}

#[tokio::test]
async fn codex_suppresses_local_credentials_for_env_overrides_and_wrappers_but_keeps_custom_profiles()
 {
    let dir = home();
    let h = dir.path().to_string_lossy().into_owned();
    let h = h.as_str();
    let default_dir = dir.path().join(".codex");
    let custom_dir = dir.path().join("work-codex");
    write_auth(&default_dir, "default-token", Some("default-acct"));
    write_auth(&custom_dir, "work-token", Some("work-acct"));
    let custom = custom_dir.to_string_lossy().into_owned();
    let custom = custom.as_str();
    let base = dir.path();

    // A custom CODEX_HOME with a custom binary path still works.
    let accounts = discover(&session(
        base,
        "codex",
        &[("HOME", h), ("CODEX_HOME", custom)],
        Some(launch(
            "/opt/codex-nightly/codex",
            &[],
            &[("HOME", h), ("CODEX_HOME", custom)],
        )),
    ))
    .await;
    assert_eq!(ids_of(&accounts), vec!["work-acct"]);

    // Exporting OPENAI_API_KEY alone does not override the ChatGPT login in auth.json.
    let key = [("HOME", h), ("OPENAI_API_KEY", "sk-openai-key")];
    let accounts = discover(&session(
        base,
        "codex",
        &key,
        Some(launch("codex", &[], &key)),
    ))
    .await;
    assert_eq!(ids_of(&accounts), vec!["default-acct"]);
    let accounts = discover(&global(base, &key, Some(launch("codex", &[], &key)))).await;
    assert_eq!(ids_of(&accounts), vec!["default-acct"]);
    // `codex.exe` and `CODEX.CMD` are the default binary too.
    for command in ["C:\\tools\\codex.exe", "CODEX.CMD", "  codex  "] {
        let accounts = discover(&global(
            base,
            &[("HOME", h)],
            Some(launch(command, &[], &[])),
        ))
        .await;
        assert_eq!(ids_of(&accounts), vec!["default-acct"], "{command}");
    }

    // Session scope skips local logins for Codex env overrides and wrappers.
    let session_overrides: Vec<(Env, Option<Launch>)> = vec![
        (vec![("CODEX_API_KEY", "sk-codex-key")], None),
        (vec![("CODEX_ACCESS_TOKEN", "at-codex-token")], None),
        (
            vec![("OPENAI_BASE_URL", "https://proxy.example.test/v1")],
            None,
        ),
        (
            vec![
                ("OPENAI_BASE_URL", "https://proxy.example.test/v1"),
                ("OPENAI_API_KEY", "sk-openai-key"),
            ],
            None,
        ),
        (
            vec![],
            Some(launch(
                "/opt/homebrew/bin/teamcodex",
                &["run", "--"],
                &[("HOME", h)],
            )),
        ),
        (
            vec![],
            Some(launch(
                "/usr/local/bin/codex-proxy-wrapper",
                &[],
                &[("HOME", h), ("CODEX_HOME", custom)],
            )),
        ),
    ];
    for (extra, launch) in session_overrides {
        let mut env_pairs = vec![("HOME", h)];
        env_pairs.extend(extra);
        assert!(
            discover(&session(base, "codex", &env_pairs, launch))
                .await
                .is_empty(),
            "{env_pairs:?}"
        );
    }

    // Global scope skips local logins for wrappers and Codex env overrides.
    assert!(
        discover(&global(
            base,
            &[("HOME", h)],
            Some(launch(
                "/opt/homebrew/bin/teamcodex",
                &["run", "--"],
                &[("HOME", h)]
            ))
        ))
        .await
        .is_empty()
    );
    for (name, value) in [
        ("CODEX_API_KEY", "sk-codex-key"),
        ("CODEX_ACCESS_TOKEN", "at-codex-token"),
        ("OPENAI_BASE_URL", "https://proxy.example.test/v1"),
    ] {
        let launch_env = [("HOME", h), (name, value)];
        assert!(
            discover(&global(
                base,
                &[("HOME", h)],
                Some(launch("codex", &[], &launch_env))
            ))
            .await
            .is_empty(),
            "{name}"
        );
        assert!(
            discover(&global(base, &launch_env, None)).await.is_empty(),
            "{name}"
        );
    }
    // A whitespace-only override is no override.
    let accounts = discover(&global(base, &[("HOME", h), ("CODEX_API_KEY", "  ")], None)).await;
    assert_eq!(ids_of(&accounts), vec!["default-acct"]);
}

#[tokio::test]
async fn configured_launch_selects_codex_home_and_suppresses_foreign_auth() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("work");
    write_auth(&home.join(".codex"), "fixture", Some("work"));
    let path = home.to_string_lossy();
    let scope = session(
        dir.path(),
        "codex",
        &[],
        Some(launch("codex", &[], &[("USERPROFILE", &path)])),
    );
    assert_eq!(ids_of(&discover(&scope).await), vec!["work"]);
    let foreign = session(
        &home,
        "codex",
        &[],
        Some(launch(
            "codex",
            &[],
            &[("OPENAI_BASE_URL", "https://other.test")],
        )),
    );
    assert!(discover(&foreign).await.is_empty());
}

#[tokio::test]
async fn codex_global_launch_home_replaces_the_scope_home() {
    let dir = home();
    let launch_home = dir.path().join("launch-home");
    write_auth(&launch_home.join(".codex"), "t", Some("launch-acct"));
    write_auth(&dir.path().join(".codex"), "t", Some("scope-acct"));
    let lh = launch_home.to_string_lossy().into_owned();
    let accounts = discover(&global(
        dir.path(),
        &[],
        Some(launch("codex", &[], &[("HOME", &lh)])),
    ))
    .await;
    assert_eq!(ids_of(&accounts), vec!["launch-acct"]);
}

#[test]
fn codex_plugin_contributes_the_codex_source() {
    let plugin = super::plugin();
    assert_eq!(plugin.info().id, "codex-usage");
    let sources = plugin.usage_sources();
    assert_eq!(sources.len(), 1);
    let meta = sources[0].meta();
    assert_eq!((meta.id.as_str(), meta.label.as_str()), ("codex", "Codex"));
    assert_eq!(meta.provider.as_deref(), Some("codex"));
    assert_eq!(meta.providers, ["codex", "opencode", "pi", "omp"]);
    assert!(meta.icon.as_deref().is_some_and(|i| i.starts_with("<svg")));
}

/// Reads the real Codex login on this machine and asks chatgpt.com. Run with
/// `cargo test -p paseo-plugins codex_live -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "reads the real ~/.codex/auth.json and calls chatgpt.com"]
async fn codex_live_report() {
    let scope = UsageScope {
        home: dirs::home_dir().expect("home"),
        env: std::env::vars().collect(),
        launch: None,
        kind: ScopeKind::Global,
    };
    let source = CodexUsage::new(super::DEFAULT_BASE_URL);
    let accounts = source.discover(&scope).await.expect("discover");
    println!("{} account(s)", accounts.len());
    for account in accounts {
        let report = source.fetch(&scope, &account.input).await;
        println!(
            "{} {:?}\n{}",
            account.key,
            account.label,
            serde_json::to_string_pretty(&report).expect("json")
        );
    }
}
