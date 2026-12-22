//! Translated from `plugins/claude-usage-source/server/{usage,stores,keychain}.test.ts` (Claude
//! Code stores only; the Pi and OMP cases wait for those stores).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use paseo_plugin::usage::{
    AvailableReport, BalanceUnit, Launch, ScopeKind, Tone, UsageAccount, UsageProblem, UsageReport,
    UsageScope, UsageSource, UsageWindow,
};
use serde_json::{Value, json};

use super::keychain::{SecurityRunner, keychain_account, read_keychain_credentials};
use super::*;

// ---------------------------------------------------------------- fixtures

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
}

fn reply(status: u16, body: Value) -> Reply {
    Reply {
        status,
        headers: vec![("content-type", "application/json".into())],
        body: body.to_string(),
    }
}

fn empty(status: u16) -> Reply {
    Reply {
        status,
        headers: Vec::new(),
        body: String::new(),
    }
}

#[derive(Clone, Debug)]
struct Call {
    path: String,
    headers: HeaderMap,
}

impl Call {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }
}

type Handler = Arc<dyn Fn(&Call) -> Reply + Send + Sync>;

/// A local stand-in for `api.anthropic.com`.
struct Api {
    base: String,
    handler: Arc<Mutex<Handler>>,
    calls: Arc<Mutex<Vec<Call>>>,
}

impl Api {
    async fn start(handler: impl Fn(&Call) -> Reply + Send + Sync + 'static) -> Api {
        let handler: Arc<Mutex<Handler>> = Arc::new(Mutex::new(Arc::new(handler)));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (h, c) = (handler.clone(), calls.clone());
        let router = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
            let (h, c) = (h.clone(), c.clone());
            async move {
                let call = Call {
                    path: uri.path().to_string(),
                    headers,
                };
                c.lock().expect("calls").push(call.clone());
                let handler = h.lock().expect("handler").clone();
                let out = handler(&call);
                let mut response: Response =
                    (StatusCode::from_u16(out.status).expect("status"), out.body).into_response();
                for (name, value) in out.headers {
                    response.headers_mut().insert(
                        HeaderName::from_static(name),
                        HeaderValue::from_str(&value).expect("header"),
                    );
                }
                response
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move { axum::serve(listener, router).await });
        Api {
            base,
            handler,
            calls,
        }
    }

    /// Serves `body` from the usage endpoint and nothing else.
    async fn usage(body: Value) -> Api {
        Api::start(move |call| match call.path.as_str() {
            "/api/oauth/usage" => reply(200, body.clone()),
            _ => empty(404),
        })
        .await
    }

    fn set(&self, handler: impl Fn(&Call) -> Reply + Send + Sync + 'static) {
        *self.handler.lock().expect("handler") = Arc::new(handler);
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().expect("calls").clone()
    }

    fn count(&self, path: &str) -> usize {
        self.calls().iter().filter(|c| c.path == path).count()
    }
}

fn profile(account: &str, org: &str, email: Option<&str>) -> Reply {
    let mut account = json!({ "uuid": account });
    if let Some(email) = email {
        account["email"] = json!(email);
    }
    reply(
        200,
        json!({ "account": account, "organization": { "uuid": org } }),
    )
}

type KeychainItem = Box<dyn Fn(&str, &str) -> Option<Value> + Send + Sync>;
type SecurityAnswer = Box<dyn Fn(&[String]) -> Option<String> + Send + Sync>;

struct FakeKeychain {
    reads: Mutex<Vec<String>>,
    item: KeychainItem,
}

#[async_trait]
impl Keychain for FakeKeychain {
    async fn read(&self, service: &str, account: &str) -> Option<Value> {
        self.reads
            .lock()
            .expect("reads")
            .push(format!("{service}:{account}"));
        (self.item)(service, account)
    }
}

fn keychain(
    item: impl Fn(&str, &str) -> Option<Value> + Send + Sync + 'static,
) -> Arc<FakeKeychain> {
    Arc::new(FakeKeychain {
        reads: Mutex::new(Vec::new()),
        item: Box::new(item),
    })
}

fn keychain_token(token: &str) -> Arc<FakeKeychain> {
    let item = json!({ "claudeAiOauth": { "accessToken": token } });
    keychain(move |_, _| Some(item.clone()))
}

struct FakeSecurity {
    calls: Mutex<Vec<Vec<String>>>,
    answer: SecurityAnswer,
}

#[async_trait]
impl SecurityRunner for FakeSecurity {
    async fn run(&self, args: &[String]) -> Option<String> {
        self.calls.lock().expect("calls").push(args.to_vec());
        (self.answer)(args)
    }
}

fn security(answer: impl Fn(&[String]) -> Option<String> + Send + Sync + 'static) -> FakeSecurity {
    FakeSecurity {
        calls: Mutex::new(Vec::new()),
        answer: Box::new(answer),
    }
}

struct TestClock(Arc<AtomicI64>);

impl TestClock {
    fn at(ms: i64) -> TestClock {
        TestClock(Arc::new(AtomicI64::new(ms)))
    }
    fn clock(&self) -> Clock {
        let now = self.0.clone();
        Arc::new(move || now.load(Ordering::SeqCst))
    }
    fn advance(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
    fn set(&self, ms: i64) {
        self.0.store(ms, Ordering::SeqCst);
    }
}

fn source(api: &Api) -> ClaudeUsage {
    ClaudeUsage::with(api.base.clone(), None, Arc::new(system_now_ms)).with_random(Arc::new(|| 0.0))
}

fn source_with(api: &Api, keychain: Option<Arc<dyn Keychain>>, clock: Clock) -> ClaudeUsage {
    ClaudeUsage::with(api.base.clone(), keychain, clock).with_random(Arc::new(|| 0.0))
}

fn env(pairs: &[(&str, &str)]) -> Env {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn global(home: &Path, pairs: &[(&str, &str)]) -> UsageScope {
    UsageScope {
        home: home.to_path_buf(),
        env: env(pairs),
        launch: None,
        kind: ScopeKind::Global,
    }
}

fn session(provider: &str, pairs: &[(&str, &str)]) -> UsageScope {
    UsageScope {
        home: PathBuf::from("/unused-default-home"),
        env: env(pairs),
        launch: None,
        kind: ScopeKind::Session {
            provider: provider.into(),
            model: None,
            offline: false,
        },
    }
}

fn launch(command: &str, args: &[&str], pairs: &[(&str, &str)]) -> Option<Launch> {
    Some(Launch {
        command: command.into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        env: env(pairs),
    })
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn cred_path(dir: &Path) -> String {
    format!("{}/.credentials.json", s(dir))
}

fn write_json(path: &Path, value: Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, value.to_string()).expect("write");
}

fn write_creds(dir: &Path, token: &str) {
    write_json(
        &dir.join(".credentials.json"),
        json!({ "claudeAiOauth": {
            "accessToken": token,
            "refreshToken": "rt_test",
            "subscriptionType": "pro",
            "rateLimitTier": "default_1x",
        }}),
    );
}

fn claude_input(dir: &Path) -> Value {
    json!({ "route": { "store": "claude", "path": cred_path(dir) } })
}

fn keychain_input(service: &str, account: &str) -> Value {
    json!({ "route": { "store": "keychain", "service": service, "account": account } })
}

fn hashed_service(dir: &str) -> String {
    format!("Claude Code-credentials-{}", &sha256_hex(dir)[..8])
}

fn claude_response() -> Value {
    json!({
        "five_hour": { "utilization": 11, "resets_at": "2026-06-01T21:00:00Z" },
        "seven_day": { "utilization": 1, "resets_at": "2026-06-04T00:00:00Z" },
        "seven_day_opus": { "utilization": 0.5, "resets_at": "2026-06-04T00:00:00Z" },
    })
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

fn rejected_report(status: u16) -> UsageReport {
    UsageReport::Unavailable {
        problem: UsageProblem::Rejected {
            status,
            refreshed_by: Some("claude".into()),
        },
    }
}

fn is_hex64(key: &str) -> bool {
    key.len() == 64
        && key
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase())
}

fn ids(windows: &[UsageWindow]) -> Vec<&str> {
    windows.iter().map(|w| w.id.as_str()).collect()
}

/// Fetch through the credential file in a fresh home.
async fn fetch_body(body: Value) -> AvailableReport {
    let dir = tmp();
    write_creds(dir.path(), "at_valid");
    let api = Api::usage(body).await;
    available(
        source(&api)
            .fetch(&global(dir.path(), &[]), &claude_input(dir.path()))
            .await,
    )
}

async fn windows_for(body: Value) -> Vec<UsageWindow> {
    fetch_body(body).await.windows
}

fn account_for<'a>(accounts: &'a [UsageAccount], route: &Value) -> &'a UsageAccount {
    accounts
        .iter()
        .find(|a| a.input["route"] == *route)
        .expect("Expected discovered login")
}

// ---------------------------------------------------------------- metadata

#[test]
fn claude_source_meta_matches_the_ts_registration() {
    let meta = ClaudeUsage::new().meta();
    assert_eq!(meta.id, "claude");
    assert_eq!(meta.label, "Claude");
    assert_eq!(meta.provider.as_deref(), Some("claude"));
    assert_eq!(meta.providers, vec!["claude".to_string()]);
    assert!(meta.icon.as_deref().is_some_and(|i| i.contains("<svg")));
    let sources = plugin().usage_sources();
    assert_eq!(sources.len(), 1);
    assert_eq!(plugin().info().id, "claude-usage");
}

#[test]
fn claude_plan_label_capitalizes_and_appends_the_tier() {
    use super::report::plan_label;
    assert_eq!(
        plan_label(Some("pro"), Some("default_1x")).as_deref(),
        Some("Pro 1x")
    );
    assert_eq!(
        plan_label(Some("max"), Some("default_claude_max_20x")).as_deref(),
        Some("Max 20x")
    );
    assert_eq!(plan_label(Some("team"), None).as_deref(), Some("Team"));
    assert_eq!(plan_label(Some("team"), Some("")).as_deref(), Some("Team"));
    assert_eq!(plan_label(Some(""), Some("x_1")), None);
    assert_eq!(plan_label(None, Some("x_1")), None);
}

#[test]
fn claude_iso_and_wait_formatting_match_js() {
    assert_eq!(
        iso_from_ms(0.0).as_deref(),
        Some("1970-01-01T00:00:00.000Z")
    );
    assert_eq!(
        iso_from_ms(1_780_347_600_123.9).as_deref(),
        Some("2026-06-01T21:00:00.123Z")
    );
    assert_eq!(
        iso_from_ms(-1.0).as_deref(),
        Some("1969-12-31T23:59:59.999Z")
    );
    assert_eq!(iso_from_ms(9e15), None);
    assert_eq!(retry_after_ms(Some("12"), 0.0), Some(12_000.0));
    assert_eq!(retry_after_ms(Some("-5"), 0.0), Some(0.0));
    assert_eq!(retry_after_ms(Some(""), 0.0), None);
    assert_eq!(retry_after_ms(Some("soon"), 0.0), None);
    assert_eq!(
        retry_after_ms(Some("Thu, 01 Jan 1970 00:01:00 GMT"), 1000.0),
        Some(59_000.0)
    );
}

// ---------------------------------------------------------------- keychain.test.ts

#[test]
fn claude_keychain_account_uses_a_supported_username_verbatim() {
    assert_eq!(keychain_account(Some("thomas.benoit")), "thomas.benoit");
}

#[test]
fn claude_keychain_account_falls_back_for_a_rejected_character() {
    assert_eq!(
        keychain_account(Some("first.last@example.com")),
        "claude-code-user"
    );
    assert_eq!(keychain_account(Some("")), "claude-code-user");
    assert_eq!(keychain_account(None), "claude-code-user");
}

#[test]
fn claude_keychain_account_reads_user_from_the_scope_env() {
    use super::store::default_keychain_account;
    assert_eq!(
        default_keychain_account(&env(&[("USER", "ci-runner")])),
        "ci-runner"
    );
    assert_eq!(
        default_keychain_account(&env(&[("USER", "first.last@example.com")])),
        "claude-code-user"
    );
}

const SERVICE: &str = "Claude Code-credentials";

fn find_args(with_account: Option<&str>) -> Vec<String> {
    let mut args = vec!["find-generic-password".to_string()];
    if let Some(account) = with_account {
        args.extend(["-a".to_string(), account.to_string()]);
    }
    args.extend(["-w", "-s", SERVICE].map(String::from));
    args
}

#[tokio::test]
async fn claude_keychain_looks_up_by_account_and_stops_when_it_exists() {
    let run =
        security(|_| Some(json!({ "claudeAiOauth": { "accessToken": "at_fresh" } }).to_string()));
    let credentials = read_keychain_credentials(&run, "claude-code-user", SERVICE).await;
    assert_eq!(
        credentials,
        Some(json!({ "claudeAiOauth": { "accessToken": "at_fresh" } }))
    );
    assert_eq!(
        *run.calls.lock().expect("calls"),
        vec![find_args(Some("claude-code-user"))]
    );
}

#[tokio::test]
async fn claude_keychain_falls_back_to_the_account_less_lookup() {
    let run = security(|args| {
        (!args.contains(&"-a".to_string()))
            .then(|| json!({ "claudeAiOauth": { "accessToken": "at_legacy" } }).to_string())
    });
    let credentials = read_keychain_credentials(&run, "claude-code-user", SERVICE).await;
    assert_eq!(
        credentials,
        Some(json!({ "claudeAiOauth": { "accessToken": "at_legacy" } }))
    );
    assert_eq!(run.calls.lock().expect("calls")[1], find_args(None));
}

#[tokio::test]
async fn claude_keychain_falls_through_when_the_account_item_has_no_token() {
    let run = security(|args| {
        Some(if args.contains(&"-a".to_string()) {
            json!({ "claudeAiOauth": { "subscriptionType": "team" } }).to_string()
        } else {
            json!({ "claudeAiOauth": { "accessToken": "at_legacy" } }).to_string()
        })
    });
    let credentials = read_keychain_credentials(&run, "claude-code-user", SERVICE).await;
    assert_eq!(
        credentials,
        Some(json!({ "claudeAiOauth": { "accessToken": "at_legacy" } }))
    );
    assert_eq!(run.calls.lock().expect("calls").len(), 2);
}

#[tokio::test]
async fn claude_keychain_is_none_without_any_item() {
    let run = security(|_| None);
    assert_eq!(
        read_keychain_credentials(&run, "claude-code-user", SERVICE).await,
        None
    );
}

#[tokio::test]
async fn claude_keychain_tries_the_next_lookup_when_the_item_does_not_parse() {
    let run = security(|args| {
        Some(if args.contains(&"-a".to_string()) {
            "not-json".to_string()
        } else {
            json!({ "claudeAiOauth": { "accessToken": "at_legacy" } }).to_string()
        })
    });
    assert_eq!(
        read_keychain_credentials(&run, "claude-code-user", SERVICE).await,
        Some(json!({ "claudeAiOauth": { "accessToken": "at_legacy" } }))
    );
}

#[tokio::test]
async fn claude_reads_the_explicit_credential_file() {
    let dir = tmp();
    write_json(
        &dir.path().join(".credentials.json"),
        json!({ "claudeAiOauth": { "accessToken": "fixture-file" } }),
    );
    let api = Api::usage(json!({ "five_hour": { "utilization": 12 } })).await;
    let report = source(&api)
        .fetch(&global(dir.path(), &[]), &claude_input(dir.path()))
        .await;
    assert!(matches!(report, UsageReport::Available(_)));
    assert_eq!(
        api.calls()[0].header("authorization"),
        "Bearer fixture-file"
    );
}

#[tokio::test]
async fn claude_discovery_reads_the_configured_credential_file() {
    let dir = tmp();
    write_json(
        &dir.path().join(".credentials.json"),
        json!({ "claudeAiOauth": { "accessToken": "fixture-default" } }),
    );
    let api = Api::start(|call| match call.path.as_str() {
        "/api/oauth/profile" => profile("fixture-account", "fixture-org", None),
        _ => reply(200, json!({ "five_hour": { "utilization": 12 } })),
    })
    .await;
    let usage = source(&api);
    let scope = global(dir.path(), &[("CLAUDE_CONFIG_DIR", &s(dir.path()))]);
    let accounts = usage.discover(&scope).await.expect("discover");
    assert_eq!(
        accounts,
        vec![UsageAccount {
            key: "fixture-account.fixture-org".into(),
            label: None,
            harness: Some("Claude".into()),
            provider: Some("claude".into()),
            input: json!({
                "route": { "store": "claude", "path": cred_path(dir.path()) },
                "accountKey": "fixture-account.fixture-org",
            }),
        }]
    );
    let report = usage.fetch(&scope, &accounts[0].input).await;
    assert!(matches!(report, UsageReport::Available(_)));
    assert!(
        api.calls()
            .iter()
            .all(|c| c.header("authorization") == "Bearer fixture-default")
    );
}

#[tokio::test]
async fn claude_fetch_errors_without_fetching_when_the_file_has_no_credentials() {
    let dir = tmp();
    let api = Api::start(|_| empty(500)).await;
    let report = source(&api)
        .fetch(&global(dir.path(), &[]), &claude_input(dir.path()))
        .await;
    assert_eq!(error(report), "Claude login store no longer exists");
    assert!(api.calls().is_empty());
}

#[tokio::test]
async fn claude_keychain_token_401_is_unavailable_without_refresh() {
    let run = Arc::new(security(|_| {
        Some(
            json!({ "claudeAiOauth": { "accessToken": "fixture-expired", "refreshToken": "fixture-refresh" } })
                .to_string(),
        )
    }));
    struct Shared(Arc<FakeSecurity>);
    #[async_trait]
    impl SecurityRunner for Shared {
        async fn run(&self, args: &[String]) -> Option<String> {
            self.0.run(args).await
        }
    }
    let api = Api::start(|_| empty(401)).await;
    let usage = source_with(
        &api,
        Some(Arc::new(SecurityKeychain(Shared(run.clone())))),
        Arc::new(system_now_ms),
    );
    let report = usage
        .fetch(
            &global(
                Path::new("/nonexistent-paseo-test-home"),
                &[("USER", "fixture-account")],
            ),
            &json!({ "route": { "store": "keychain" } }),
        )
        .await;
    assert_eq!(report, rejected_report(401));
    assert_eq!(api.calls().len(), 1);
    let calls = run.calls.lock().expect("calls").clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0][2], "fixture-account");
    assert_eq!(calls[0][5], SERVICE);
}

// ---------------------------------------------------------------- stores.test.ts (Claude cases)

fn pi_profile(call: &Call) -> Reply {
    assert!(call.header("authorization").starts_with("Bearer fixture-"));
    profile("pi-account", "pi-org", None)
}

#[tokio::test]
async fn claude_keychain_login_replaces_the_fallback_file() {
    let home = tmp();
    write_json(
        &home.path().join(".claude/.credentials.json"),
        json!({ "claudeAiOauth": { "accessToken": "fixture-file", "expiresAt": 500 } }),
    );
    let api = Api::start(pi_profile).await;
    let usage = source_with(
        &api,
        Some(keychain_token("fixture-keychain")),
        TestClock::at(1000).clock(),
    );
    let accounts = usage
        .discover(&global(home.path(), &[("USER", "fixture-user")]))
        .await
        .expect("discover");
    let inputs: Vec<&Value> = accounts.iter().map(|a| &a.input).collect();
    assert_eq!(
        inputs,
        vec![&json!({
            "route": { "store": "keychain", "service": SERVICE, "account": "fixture-user" },
            "accountKey": "pi-account.pi-org",
        })]
    );
}

#[tokio::test]
async fn claude_account_metadata_alone_does_not_discover_a_login() {
    let home = tmp();
    write_json(
        &home.path().join(".claude.json"),
        json!({ "oauthAccount": { "accountUuid": "old", "organizationUuid": "old-org" } }),
    );
    let api = Api::start(pi_profile).await;
    let accounts = source(&api)
        .discover(&global(home.path(), &[]))
        .await
        .expect("discover");
    assert!(accounts.is_empty());
}

#[tokio::test]
async fn claude_keychain_identity_belongs_to_its_token_not_stale_metadata() {
    let home = tmp();
    write_json(
        &home.path().join(".claude.json"),
        json!({ "oauthAccount": { "accountUuid": "stale", "organizationUuid": "stale-org" } }),
    );
    let api = Api::start(pi_profile).await;
    let usage = source_with(
        &api,
        Some(keychain_token("fixture-keychain-other")),
        TestClock::at(1000).clock(),
    );
    let accounts = usage
        .discover(&global(home.path(), &[("USER", "fixture-user")]))
        .await
        .expect("discover");
    assert_eq!(
        accounts,
        vec![UsageAccount {
            key: "pi-account.pi-org".into(),
            label: None,
            harness: Some("Claude".into()),
            provider: Some("claude".into()),
            input: json!({
                "route": { "store": "keychain", "service": SERVICE, "account": "fixture-user" },
                "accountKey": "pi-account.pi-org",
            }),
        }]
    );
}

#[tokio::test]
async fn claude_discovery_honors_claude_config_dir() {
    let home = tmp();
    let directory = home.path().join("configured-claude");
    let ignored = home.path().join("other-home");
    write_json(
        &directory.join(".credentials.json"),
        json!({ "claudeAiOauth": { "accessToken": "fixture-configured" } }),
    );
    write_json(
        &ignored.join(".credentials.json"),
        json!({ "claudeAiOauth": { "accessToken": "fixture-other" } }),
    );
    let api = Api::start(pi_profile).await;
    let accounts = source(&api)
        .discover(&global(
            home.path(),
            &[
                ("CLAUDE_CONFIG_DIR", &s(&directory)),
                ("CLAUDE_HOME", &s(&ignored)),
            ],
        ))
        .await
        .expect("discover");
    let inputs: Vec<&Value> = accounts.iter().map(|a| &a.input).collect();
    assert_eq!(
        inputs,
        vec![&json!({
            "route": { "store": "claude", "path": cred_path(&directory) },
            "accountKey": "pi-account.pi-org",
        })]
    );
}

// ---------------------------------------------------------------- usage.test.ts: fetch

#[tokio::test]
async fn claude_fetches_usage_coerces_numbers_and_sends_oauth_headers() {
    let dir = tmp();
    write_creds(dir.path(), "at_valid");
    let mut body = claude_response();
    body["five_hour"]["utilization"] = json!("11");
    let api = Api::usage(body).await;
    let report = available(
        source(&api)
            .fetch(&global(dir.path(), &[]), &claude_input(dir.path()))
            .await,
    );
    assert_eq!(report.plan_label.as_deref(), Some("Pro 1x"));
    let used: Vec<(&str, Option<f64>)> = report
        .windows
        .iter()
        .map(|w| (w.id.as_str(), w.used_pct))
        .collect();
    assert_eq!(
        used,
        vec![
            ("five_hour", Some(11.0)),
            ("weekly", Some(1.0)),
            ("weekly_model_opus", Some(0.5)),
        ]
    );
    let call = &api.calls()[0];
    assert_eq!(call.path, "/api/oauth/usage");
    assert_eq!(call.header("authorization"), "Bearer at_valid");
    assert_eq!(call.header("accept"), "application/json");
    assert_eq!(call.header("anthropic-beta"), "oauth-2025-04-20");
}

#[tokio::test]
async fn claude_window_shape_matches_the_ts_output() {
    let report = fetch_body(claude_response()).await;
    let wire = serde_json::to_value(&report.windows).expect("serialize");
    assert_eq!(
        wire,
        json!([
            {
                "id": "five_hour", "label": "Session", "short_label": "5h", "summary": true,
                "used_pct": 11.0, "remaining_pct": 89.0, "resets_at": "2026-06-01T21:00:00Z",
                "duration_seconds": 18000, "tone": "ok",
            },
            {
                "id": "weekly", "label": "Weekly", "short_label": "wk", "summary": true,
                "used_pct": 1.0, "remaining_pct": 99.0, "resets_at": "2026-06-04T00:00:00Z",
                "duration_seconds": 604800, "tone": "ok",
            },
            {
                "id": "weekly_model_opus", "label": "Weekly \u{b7} Opus", "short_label": "wk Opus",
                "used_pct": 0.5, "remaining_pct": 99.5, "resets_at": "2026-06-04T00:00:00Z",
                "duration_seconds": 604800, "tone": "ok",
            },
        ])
    );
    assert!(report.balances.is_empty());
    assert!(report.details.is_empty());
}

#[tokio::test]
async fn claude_reports_usd_extra_usage_with_and_without_windows() {
    for has_windows in [false, true] {
        let mut body = if has_windows {
            claude_response()
        } else {
            json!({})
        };
        body["extra_usage"] = json!({
            "is_enabled": true, "monthly_limit": 5000, "used_credits": 1250, "currency": "USD",
        });
        let report = fetch_body(body).await;
        assert_eq!(report.balances.len(), 1, "has_windows={has_windows}");
        let balance = &report.balances[0];
        assert_eq!(balance.id, "extra_usage_monthly");
        assert_eq!(balance.label, "Extra usage");
        assert_eq!(balance.short_label.as_deref(), Some("extra"));
        assert_eq!(balance.used, Some(12.5));
        assert_eq!(balance.remaining, Some(37.5));
        assert_eq!(balance.limit, Some(50.0));
        assert_eq!(balance.unit, BalanceUnit::Usd);
        assert_eq!(balance.tone, Some(Tone::Ok));
        assert!(
            report
                .details
                .iter()
                .any(|d| d.id == "extra_usage" && d.value == "Enabled")
        );
    }
}

#[tokio::test]
async fn claude_extra_usage_edges() {
    // Disabled, lower-case currency, spent past the limit.
    let mut body = claude_response();
    body["extra_usage"] = json!({
        "is_enabled": false, "monthly_limit": "1000", "used_credits": 1200, "currency": "usd",
    });
    let report = fetch_body(body).await;
    assert_eq!(report.details[0].value, "Disabled");
    let balance = &report.balances[0];
    assert_eq!(
        (balance.used, balance.remaining, balance.limit, balance.tone),
        (Some(12.0), Some(0.0), Some(10.0), Some(Tone::Danger))
    );
    // Only a limit: no remaining, default tone.
    let mut body = claude_response();
    body["extra_usage"] = json!({ "monthly_limit": 1000, "currency": "USD" });
    let report = fetch_body(body).await;
    let balance = &report.balances[0];
    assert_eq!(
        (balance.used, balance.remaining, balance.limit, balance.tone),
        (None, None, Some(10.0), Some(Tone::Default))
    );
    assert!(report.details.is_empty());
    // Neither amount: no balance.
    let mut body = claude_response();
    body["extra_usage"] = json!({ "currency": "USD", "is_enabled": true });
    let report = fetch_body(body).await;
    assert!(report.balances.is_empty());
}

#[tokio::test]
async fn claude_no_extra_usage_balance_for_other_currencies() {
    for currency in [json!("EUR"), Value::Null, json!("missing")] {
        let mut extra = json!({ "monthly_limit": 5000, "used_credits": 1250 });
        if currency != json!("missing") {
            extra["currency"] = currency.clone();
        }
        let mut body = claude_response();
        body["extra_usage"] = extra;
        assert!(
            fetch_body(body).await.balances.is_empty(),
            "currency {currency}"
        );
    }
}

#[tokio::test]
async fn claude_accepts_a_null_resets_at() {
    let windows = windows_for(json!({
        "five_hour": { "utilization": 0, "resets_at": null },
        "seven_day": { "utilization": 1, "resets_at": "2026-06-04T00:00:00Z" },
    }))
    .await;
    assert_eq!(windows[0].id, "five_hour");
    assert_eq!(windows[0].used_pct, Some(0.0));
    assert_eq!(windows[0].resets_at, None);
    assert_eq!(windows[1].id, "weekly");
    assert_eq!(windows[1].used_pct, Some(1.0));
}

#[tokio::test]
async fn claude_malformed_top_level_window_is_an_error() {
    let dir = tmp();
    write_creds(dir.path(), "at_valid");
    let api = Api::usage(json!({ "five_hour": { "utilization": "lots" } })).await;
    let report = source(&api)
        .fetch(&global(dir.path(), &[]), &claude_input(dir.path()))
        .await;
    assert!(error(report).starts_with("Unexpected Claude usage response"));
}

#[tokio::test]
async fn claude_discovers_no_logins_in_an_empty_home_or_unrelated_files() {
    for unrelated in [false, true] {
        let home = tmp();
        if unrelated {
            std::fs::write(home.path().join("unrelated.json"), "{}").expect("write");
        }
        let api = Api::start(|_| empty(500)).await;
        let accounts = source(&api)
            .discover(&global(home.path(), &[]))
            .await
            .expect("discover");
        assert!(accounts.is_empty());
    }
}

#[tokio::test]
async fn claude_401_is_unavailable_without_refreshing_or_rewriting_credentials() {
    let dir = tmp();
    write_creds(dir.path(), "at_expired");
    let path = dir.path().join(".credentials.json");
    let before = std::fs::read_to_string(&path).expect("read");
    let api = Api::start(|call| match call.path.as_str() {
        "/api/oauth/usage" => empty(401),
        other => panic!("Unmocked: {other}"),
    })
    .await;
    let report = source(&api)
        .fetch(&global(dir.path(), &[]), &claude_input(dir.path()))
        .await;
    assert_eq!(report, rejected_report(401));
    assert_eq!(api.calls().len(), 1);
    assert_eq!(std::fs::read_to_string(&path).expect("read"), before);
}

#[tokio::test]
async fn claude_bars_escalate_as_they_fill() {
    for (utilization, tone) in [(10, Tone::Ok), (75, Tone::Warning), (99, Tone::Danger)] {
        let windows = windows_for(json!({
            "seven_day": { "utilization": utilization, "resets_at": "2026-06-04T00:00:00Z" },
        }))
        .await;
        assert_eq!(ids(&windows), vec!["weekly"]);
        assert_eq!(windows[0].tone, Some(tone));
    }
}

// ---------------------------------------------------------------- scoped weekly limits

fn fable_limit(overrides: Value) -> Value {
    let mut limit = json!({
        "kind": "weekly_scoped",
        "group": "weekly",
        "percent": 0,
        "severity": "normal",
        "resets_at": "2026-06-04T00:00:00Z",
        "is_active": false,
        "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null },
    });
    if let (Some(limit), Some(overrides)) = (limit.as_object_mut(), overrides.as_object()) {
        for (k, v) in overrides {
            limit.insert(k.clone(), v.clone());
        }
    }
    limit
}

fn session_and_weekly(limits: Value) -> Value {
    json!({
        "five_hour": { "utilization": 6, "resets_at": "2026-06-01T21:00:00Z" },
        "seven_day": { "utilization": 23, "resets_at": "2026-06-04T00:00:00Z" },
        "limits": limits,
    })
}

#[tokio::test]
async fn claude_scoped_limit_renders_as_its_own_window_with_labels_and_summary() {
    let windows = windows_for(session_and_weekly(json!([fable_limit(json!({}))]))).await;
    let fable = windows
        .iter()
        .find(|w| w.id == "weekly_model_fable")
        .expect("fable");
    assert_eq!(fable.label, "Weekly \u{b7} Fable");
    let summary: Vec<(&str, bool)> = windows.iter().map(|w| (w.id.as_str(), w.summary)).collect();
    assert_eq!(
        summary,
        vec![
            ("five_hour", true),
            ("weekly", true),
            ("weekly_model_fable", false)
        ]
    );
    let short: Vec<(&str, Option<&str>)> = windows
        .iter()
        .map(|w| (w.id.as_str(), w.short_label.as_deref()))
        .collect();
    assert_eq!(
        short,
        vec![
            ("five_hour", Some("5h")),
            ("weekly", Some("wk")),
            ("weekly_model_fable", Some("wk Fable")),
        ]
    );
}

#[tokio::test]
async fn claude_scoped_window_renders_at_zero_and_inactive() {
    let windows = windows_for(json!({
        "seven_day": { "utilization": 23, "resets_at": "2026-06-04T00:00:00Z" },
        "limits": [fable_limit(json!({ "percent": 0, "is_active": false }))],
    }))
    .await;
    let fable = windows
        .iter()
        .find(|w| w.id == "weekly_model_fable")
        .expect("fable");
    assert_eq!(
        (fable.used_pct, fable.remaining_pct),
        (Some(0.0), Some(100.0))
    );
}

#[tokio::test]
async fn claude_ignores_session_and_all_models_entries() {
    let windows = windows_for(session_and_weekly(json!([
        { "kind": "session", "percent": 6, "resets_at": "2026-06-01T21:00:00Z", "scope": null },
        { "kind": "weekly_all", "percent": 23, "resets_at": "2026-06-04T00:00:00Z", "scope": null },
        fable_limit(json!({})),
    ])))
    .await;
    assert_eq!(
        ids(&windows),
        vec!["five_hour", "weekly", "weekly_model_fable"]
    );
}

#[tokio::test]
async fn claude_labels_a_surface_scoped_limit_from_its_surface_name() {
    let windows = windows_for(json!({
        "seven_day": { "utilization": 23, "resets_at": "2026-06-04T00:00:00Z" },
        "limits": [fable_limit(json!({
            "scope": { "model": null, "surface": { "id": "code", "display_name": "Code" } },
        }))],
    }))
    .await;
    let code = windows
        .iter()
        .find(|w| w.id == "weekly_surface_code")
        .expect("surface");
    assert_eq!(code.label, "Weekly \u{b7} Code");
}

#[tokio::test]
async fn claude_skips_a_scoped_limit_with_no_resolvable_label() {
    let windows = windows_for(json!({
        "seven_day": { "utilization": 23, "resets_at": "2026-06-04T00:00:00Z" },
        "limits": [fable_limit(json!({
            "scope": { "model": { "id": null, "display_name": null }, "surface": null },
        }))],
    }))
    .await;
    assert_eq!(ids(&windows), vec!["weekly"]);
    // Whitespace-only names count as missing too.
    let windows = windows_for(json!({
        "limits": [fable_limit(json!({
            "scope": { "model": { "id": "  ", "display_name": " " } },
        }))],
    }))
    .await;
    assert!(windows.is_empty());
}

#[tokio::test]
async fn claude_keeps_top_level_windows_when_a_limits_entry_is_malformed() {
    let report = fetch_body(session_and_weekly(json!([
        { "percent": "not-a-kind" },
        "not-an-object",
        fable_limit(json!({ "percent": "NaN-ish" })),
        fable_limit(json!({})),
    ])))
    .await;
    assert_eq!(
        ids(&report.windows),
        vec!["five_hour", "weekly", "weekly_model_fable"]
    );
}

#[tokio::test]
async fn claude_successful_response_without_windows_is_empty() {
    assert!(windows_for(json!({ "limits": [] })).await.is_empty());
    assert!(windows_for(json!({ "limits": null })).await.is_empty());
}

// ---------------------------------------------------------------- reconciliation matrix

const RESETS: &str = "2026-06-04T00:00:00Z";

fn scoped(scope: Value, percent: Value, resets_at: Value) -> Value {
    json!({ "kind": "weekly_scoped", "percent": percent, "resets_at": resets_at, "scope": scope })
}

fn scoped30(scope: Value) -> Value {
    scoped(scope, json!(30), json!(RESETS))
}

fn model(name: Option<&str>, id: Option<&str>) -> Value {
    json!({ "model": { "id": id, "display_name": name }, "surface": null })
}

fn surface(name: Option<&str>, id: Option<&str>) -> Value {
    json!({ "model": null, "surface": { "id": id, "display_name": name } })
}

fn legacy_omelette() -> Value {
    json!({ "utilization": 12, "resets_at": RESETS })
}

#[tokio::test]
async fn claude_matrix_legacy_only() {
    let windows = windows_for(json!({ "seven_day_omelette": legacy_omelette() })).await;
    assert_eq!(ids(&windows), vec!["weekly_model_omelette"]);
    assert_eq!(windows[0].label, "Weekly \u{b7} Omelette");
    assert_eq!(windows[0].used_pct, Some(12.0));
}

#[tokio::test]
async fn claude_matrix_limits_only() {
    let windows = windows_for(json!({
        "limits": [scoped(model(Some("Fable"), None), json!(2), json!(RESETS))],
    }))
    .await;
    assert_eq!(ids(&windows), vec!["weekly_model_fable"]);
    assert_eq!(windows[0].label, "Weekly \u{b7} Fable");
    assert_eq!(windows[0].used_pct, Some(2.0));
}

#[tokio::test]
async fn claude_matrix_both_same_limit_is_one_bar() {
    let windows = windows_for(json!({
        "seven_day_omelette": legacy_omelette(),
        "limits": [scoped30(model(Some("Omelette"), None))],
    }))
    .await;
    assert_eq!(ids(&windows), vec!["weekly_model_omelette"]);
    assert_eq!(windows[0].used_pct, Some(30.0));
}

#[tokio::test]
async fn claude_matrix_both_different_limits_are_two_bars() {
    let windows = windows_for(json!({
        "seven_day_opus": { "utilization": 8, "resets_at": RESETS },
        "limits": [scoped(model(Some("Fable"), None), json!(2), json!(RESETS))],
    }))
    .await;
    assert_eq!(
        ids(&windows),
        vec!["weekly_model_opus", "weekly_model_fable"]
    );
}

#[tokio::test]
async fn claude_matrix_neither() {
    let windows =
        windows_for(json!({ "seven_day": { "utilization": 23, "resets_at": RESETS } })).await;
    assert_eq!(ids(&windows), vec!["weekly"]);
}

#[tokio::test]
async fn claude_matrix_value_fallback_per_field() {
    let cases = [
        // (percent, resets_at) on the scoped entry → expected (used, resets)
        (
            json!(30),
            json!("2026-06-09T00:00:00Z"),
            30.0,
            "2026-06-09T00:00:00Z",
        ),
        (
            Value::Null,
            json!("2026-06-09T00:00:00Z"),
            12.0,
            "2026-06-09T00:00:00Z",
        ),
        (json!(30), Value::Null, 30.0, RESETS),
        (Value::Null, Value::Null, 12.0, RESETS),
    ];
    for (percent, resets, used, expected_resets) in cases {
        let windows = windows_for(json!({
            "seven_day_omelette": legacy_omelette(),
            "limits": [scoped(model(Some("Omelette"), None), percent, resets)],
        }))
        .await;
        assert_eq!(windows[0].used_pct, Some(used));
        assert_eq!(windows[0].resets_at.as_deref(), Some(expected_resets));
    }
}

#[tokio::test]
async fn claude_matrix_stays_empty_when_neither_side_has_a_value() {
    let windows = windows_for(json!({
        "limits": [scoped(model(Some("Fable"), None), Value::Null, Value::Null)],
    }))
    .await;
    assert_eq!(windows[0].id, "weekly_model_fable");
    assert_eq!(windows[0].used_pct, None);
    assert_eq!(windows[0].remaining_pct, None);
    assert_eq!(windows[0].tone, Some(Tone::Default));
}

#[tokio::test]
async fn claude_matrix_surface_never_matches_a_legacy_model_window() {
    let windows = windows_for(json!({
        "seven_day_omelette": legacy_omelette(),
        "limits": [scoped30(surface(Some("Omelette"), None))],
    }))
    .await;
    assert_eq!(
        ids(&windows),
        vec!["weekly_model_omelette", "weekly_surface_omelette"]
    );
    assert_eq!(windows[0].used_pct, Some(12.0));
    assert_eq!(windows[1].used_pct, Some(30.0));
}

#[tokio::test]
async fn claude_matrix_model_and_surface_of_the_same_name_stay_apart() {
    let windows = windows_for(json!({
        "limits": [
            scoped(model(Some("Code"), None), json!(4), json!(RESETS)),
            scoped(surface(Some("Code"), None), json!(9), json!(RESETS)),
        ],
    }))
    .await;
    assert_eq!(
        ids(&windows),
        vec!["weekly_model_code", "weekly_surface_code"]
    );
}

#[tokio::test]
async fn claude_matrix_ids_decide_when_both_sides_have_one() {
    let windows = windows_for(json!({
        "limits": [
            scoped(model(Some("Fable-Pro"), Some("fable-pro")), json!(4), json!(RESETS)),
            scoped(model(Some("Fable_Pro"), Some("fable_pro")), json!(9), json!(RESETS)),
        ],
    }))
    .await;
    assert_eq!(
        ids(&windows),
        vec!["weekly_model_fable-pro", "weekly_model_fable_pro"]
    );
}

#[tokio::test]
async fn claude_matrix_names_decide_without_ids_so_indistinguishable_entries_merge() {
    let windows = windows_for(json!({
        "limits": [
            scoped(model(Some("Fable Pro"), None), json!(4), json!(RESETS)),
            scoped(model(Some("Fable-Pro"), None), json!(9), json!(RESETS)),
        ],
    }))
    .await;
    assert_eq!(ids(&windows), vec!["weekly_model_fable_pro"]);
    assert_eq!(windows[0].used_pct, Some(9.0));
}

#[tokio::test]
async fn claude_matrix_renamed_scope_keeps_its_api_id() {
    let before = windows_for(json!({
        "limits": [scoped(model(Some("Fable"), Some("fable")), json!(2), json!(RESETS))],
    }))
    .await;
    let after = windows_for(json!({
        "limits": [scoped(model(Some("Fable 5"), Some("fable")), json!(2), json!(RESETS))],
    }))
    .await;
    assert_eq!(before[0].id, "weekly_model_fable");
    assert_eq!(after[0].id, "weekly_model_fable");
    assert_eq!(after[0].label, "Weekly \u{b7} Fable 5");
}

#[tokio::test]
async fn claude_matrix_one_id_whichever_representation_carries_it() {
    let via_legacy = windows_for(json!({ "seven_day_omelette": legacy_omelette() })).await;
    let via_limits = windows_for(json!({
        "limits": [scoped(model(Some("Omelette"), None), json!(12), json!(RESETS))],
    }))
    .await;
    assert_eq!(via_legacy[0].id, via_limits[0].id);
}

#[tokio::test]
async fn claude_matrix_unique_ids_when_a_verbatim_id_meets_a_normalized_name() {
    let windows = windows_for(json!({
        "limits": [
            scoped(model(Some("Fable Pro"), None), json!(1), json!(RESETS)),
            scoped(model(Some("Other"), Some("fable_pro")), json!(2), json!(RESETS)),
        ],
    }))
    .await;
    assert_eq!(
        ids(&windows),
        vec!["weekly_model_fable_pro", "weekly_model_fable_pro_2"]
    );
}

#[tokio::test]
async fn claude_matrix_unscoped_windows_come_first() {
    let windows = windows_for(json!({
        "five_hour": { "utilization": 6, "resets_at": RESETS },
        "seven_day": { "utilization": 23, "resets_at": RESETS },
        "seven_day_opus": { "utilization": 8, "resets_at": RESETS },
        "limits": [
            { "kind": "session", "percent": 6, "resets_at": RESETS, "scope": null },
            { "kind": "weekly_all", "percent": 23, "resets_at": RESETS, "scope": null },
            scoped(model(Some("Fable"), None), json!(2), json!(RESETS)),
        ],
    }))
    .await;
    assert_eq!(
        ids(&windows),
        vec![
            "five_hour",
            "weekly",
            "weekly_model_opus",
            "weekly_model_fable"
        ]
    );
}

// ---------------------------------------------------------------- usage.test.ts: identity

#[tokio::test]
async fn claude_discovery_uses_the_token_profile_instead_of_stale_config() {
    let dir = tmp();
    write_json(
        &dir.path().join(".claude.json"),
        json!({ "oauthAccount": {
            "accountUuid": "account-uuid", "organizationUuid": "org-uuid",
            "emailAddress": "test@example.com",
        }}),
    );
    write_creds(dir.path(), "fixture-local-account");
    let api =
        Api::start(|_| profile("token-account", "token-org", Some("token@example.test"))).await;
    let accounts = source(&api)
        .discover(&global(
            dir.path(),
            &[("CLAUDE_CONFIG_DIR", &s(dir.path()))],
        ))
        .await
        .expect("discover");
    let account = account_for(&accounts, &claude_input(dir.path())["route"]);
    assert_eq!(account.key, "token-account.token-org");
    assert_eq!(account.label.as_deref(), Some("token@example.test"));
}

#[tokio::test]
async fn claude_profile_identity_is_cached() {
    let dir = tmp();
    write_creds(dir.path(), "fixture-claude-token");
    let api = Api::start(|_| profile("account-uuid", "org-uuid", Some("test@example.com"))).await;
    let usage = source(&api);
    let scope = global(dir.path(), &[("CLAUDE_CONFIG_DIR", &s(dir.path()))]);
    for _ in 0..2 {
        let accounts = usage.discover(&scope).await.expect("discover");
        assert_eq!(accounts[0].key, "account-uuid.org-uuid");
        assert_eq!(accounts[0].label.as_deref(), Some("test@example.com"));
    }
    assert_eq!(api.count("/api/oauth/profile"), 1);
}

#[tokio::test]
async fn claude_identifies_the_same_credential_route_fetch_uses() {
    let dir = tmp();
    write_creds(dir.path(), "fixture-credential-token");
    write_json(&dir.path().join(".claude.json"), json!({}));
    let api = Api::start(|_| empty(401)).await;
    let usage = source(&api);
    let scope = global(dir.path(), &[("CLAUDE_CONFIG_DIR", &s(dir.path()))]);
    usage.fetch(&scope, &claude_input(dir.path())).await;
    assert_eq!(api.count("/api/oauth/usage"), 1);
    api.set(|_| profile("account-uuid", "org-uuid", Some("owner@example.test")));
    let accounts = usage.discover(&scope).await.expect("discover");
    assert_eq!(api.count("/api/oauth/profile"), 1);
    let account = account_for(&accounts, &claude_input(dir.path())["route"]);
    assert_eq!(account.key, "account-uuid.org-uuid");
    assert_eq!(account.label.as_deref(), Some("owner@example.test"));
}

#[tokio::test]
async fn claude_cached_profiles_expire_after_a_day() {
    let dir = tmp();
    write_creds(dir.path(), "ttl-fixture-token");
    let api = Api::start(|_| profile("account-uuid", "org-uuid", None)).await;
    let clock = TestClock::at(0);
    let usage = source_with(&api, None, clock.clock());
    let scope = global(dir.path(), &[("CLAUDE_CONFIG_DIR", &s(dir.path()))]);
    usage.discover(&scope).await.expect("discover");
    clock.set(5 * 60_000);
    usage.discover(&scope).await.expect("discover");
    clock.set(24 * 60 * 60_000 - 1);
    usage.discover(&scope).await.expect("discover");
    assert_eq!(api.count("/api/oauth/profile"), 1);
    clock.set(24 * 60 * 60_000);
    usage.discover(&scope).await.expect("discover");
    assert_eq!(api.count("/api/oauth/profile"), 2);
}

#[tokio::test]
async fn claude_discovery_and_fetch_share_the_keychain_route() {
    let dir = tmp();
    let dir_s = s(dir.path());
    let service = hashed_service(&dir_s);
    let api = Api::start(|_| empty(401)).await;
    let usage = source_with(
        &api,
        Some(keychain_token("keychain-fixture-token")),
        Arc::new(system_now_ms),
    );
    let scope = global(
        dir.path(),
        &[("USER", "fixture"), ("CLAUDE_CONFIG_DIR", &dir_s)],
    );
    let input = keychain_input(&service, "fixture");
    usage.fetch(&scope, &input).await;
    assert_eq!(api.count("/api/oauth/usage"), 1);
    api.set(|_| profile("keychain-account", "keychain-org", None));
    let accounts = usage.discover(&scope).await.expect("discover");
    let account = account_for(&accounts, &input["route"]);
    assert_eq!(account.key, "keychain-account.keychain-org");
    assert_eq!(account.label, None);
}

#[tokio::test]
async fn claude_discovery_and_fetch_share_the_credential_route() {
    let dir = tmp();
    write_creds(dir.path(), "home-fixture-token");
    let api = Api::start(|_| empty(401)).await;
    let usage = source(&api);
    let scope = global(dir.path(), &[("CLAUDE_CONFIG_DIR", &s(dir.path()))]);
    usage.fetch(&scope, &claude_input(dir.path())).await;
    assert_eq!(api.count("/api/oauth/usage"), 1);
    api.set(|_| profile("home-account", "home-org", None));
    let accounts = usage.discover(&scope).await.expect("discover");
    let account = account_for(&accounts, &claude_input(dir.path())["route"]);
    assert_eq!(account.key, "home-account.home-org");
    assert_eq!(account.label, None);
}

#[tokio::test]
async fn claude_profile_cache_is_bounded_across_token_rotations() {
    let dir = tmp();
    let api = Api::start(|_| profile("account", "org", None)).await;
    let usage = source(&api);
    let scope = global(dir.path(), &[("CLAUDE_CONFIG_DIR", &s(dir.path()))]);
    for index in 0..129 {
        write_creds(dir.path(), &format!("rotation-fixture-{index}"));
        usage.discover(&scope).await.expect("discover");
    }
    write_creds(dir.path(), "rotation-fixture-0");
    usage.discover(&scope).await.expect("discover");
    assert_eq!(api.count("/api/oauth/profile"), 130);
}

#[test]
fn claude_input_requires_a_route_and_rejects_raw_credentials() {
    assert!(UsageInput::parse(&json!({ "accessToken": "unused" })).is_err());
    assert!(UsageInput::parse(&json!({ "configDir": "/unused" })).is_err());
    assert!(UsageInput::parse(&json!({})).is_err());
    assert!(UsageInput::parse(&json!({ "route": { "store": "claude", "path": "" } })).is_err());
    assert!(
        UsageInput::parse(&json!({ "route": { "store": "claude", "path": "/x", "extra": 1 } }))
            .is_err()
    );
    assert!(
        UsageInput::parse(
            &json!({ "route": { "store": "claude", "path": "/x" }, "accountKey": "" })
        )
        .is_err()
    );
    assert!(UsageInput::parse(&json!({ "route": { "store": "claude", "path": "/x" } })).is_ok());
    assert!(UsageInput::parse(&json!({ "route": { "store": "keychain" } })).is_ok());
}

#[test]
fn claude_route_serializes_like_json_stringify() {
    let route = Route::Keychain {
        service: Some(SERVICE.into()),
        account: Some("fixture".into()),
    };
    assert_eq!(
        serde_json::to_string(&route).expect("serialize"),
        r#"{"store":"keychain","service":"Claude Code-credentials","account":"fixture"}"#
    );
    let route = Route::Claude {
        path: "/home/u/.claude/.credentials.json".into(),
    };
    assert_eq!(
        serde_json::to_string(&route).expect("serialize"),
        r#"{"store":"claude","path":"/home/u/.claude/.credentials.json"}"#
    );
}

#[tokio::test]
async fn claude_expired_keychain_login_is_kept_without_network_and_beats_the_file() {
    let dir = tmp();
    write_creds(dir.path(), "stale-file");
    let api = Api::start(|_| panic!("must not call network")).await;
    let item = json!({ "claudeAiOauth": { "accessToken": "expired-keychain", "expiresAt": 0 } });
    let usage = source_with(
        &api,
        Some(keychain(move |_, _| Some(item.clone()))),
        TestClock::at(10_800_000).clock(),
    );
    let scope = global(dir.path(), &[("USER", "fixture")]);
    let accounts = usage.discover(&scope).await.expect("discover");
    assert_eq!(accounts.len(), 1);
    assert!(is_hex64(&accounts[0].key));
    assert_eq!(accounts[0].harness.as_deref(), Some("Claude"));
    assert_eq!(accounts[0].provider.as_deref(), Some("claude"));
    assert_eq!(accounts[0].input, keychain_input(SERVICE, "fixture"));
    assert_eq!(
        usage.fetch(&scope, &accounts[0].input).await,
        UsageReport::Unavailable {
            problem: UsageProblem::Expired {
                expires_at: "1970-01-01T00:00:00.000Z".into(),
                refreshed_by: Some("claude".into()),
            },
        }
    );
    assert!(api.calls().is_empty());
}

#[tokio::test]
async fn claude_fetch_reports_rejected_usage_http() {
    for status in [401, 403] {
        let dir = tmp();
        write_creds(dir.path(), &format!("usage-rejection-{status}"));
        let api = Api::start(move |_| empty(status)).await;
        let report = source(&api)
            .fetch(&global(dir.path(), &[]), &claude_input(dir.path()))
            .await;
        assert_eq!(report, rejected_report(status));
    }
}

#[tokio::test]
async fn claude_rejected_profile_keeps_a_locator_keyed_account() {
    for status in [401, 403] {
        let dir = tmp();
        write_creds(dir.path(), &format!("profile-rejection-{status}"));
        let api = Api::start(move |_| empty(status)).await;
        let usage = source(&api);
        let scope = global(dir.path(), &[("CLAUDE_CONFIG_DIR", &s(dir.path()))]);
        let accounts = usage.discover(&scope).await.expect("discover");
        assert_eq!(accounts.len(), 1);
        assert!(is_hex64(&accounts[0].key));
        assert_eq!(accounts[0].harness.as_deref(), Some("Claude"));
        assert_eq!(accounts[0].input, claude_input(dir.path()));
        let before = api.calls().len();
        api.set(|_| panic!("profile already rejected"));
        assert_eq!(
            usage.fetch(&scope, &accounts[0].input).await,
            rejected_report(status)
        );
        assert_eq!(api.calls().len(), before);
    }
}

#[tokio::test]
async fn claude_profile_http_failure_keeps_a_locator_keyed_login() {
    let dir = tmp();
    write_creds(dir.path(), "profile-failure-false");
    let api = Api::start(|_| empty(500)).await;
    let usage = source(&api);
    let scope = global(dir.path(), &[("CLAUDE_CONFIG_DIR", &s(dir.path()))]);
    let accounts = usage.discover(&scope).await.expect("discover");
    let route = format!(r#"{{"store":"claude","path":"{}"}}"#, cred_path(dir.path()));
    assert_eq!(
        accounts,
        vec![UsageAccount {
            key: sha256_hex(&route),
            label: None,
            harness: Some("Claude".into()),
            provider: Some("claude".into()),
            input: claude_input(dir.path()),
        }]
    );
    assert_eq!(
        error(usage.fetch(&scope, &accounts[0].input).await),
        "Claude usage API returned 500"
    );
}

#[tokio::test]
async fn claude_profile_network_failure_keeps_a_locator_keyed_login() {
    let dir = tmp();
    write_creds(dir.path(), "profile-failure-true");
    // Nothing listens on port 1.
    let usage = ClaudeUsage::with("http://127.0.0.1:1".into(), None, Arc::new(system_now_ms));
    let scope = global(dir.path(), &[("CLAUDE_CONFIG_DIR", &s(dir.path()))]);
    let accounts = usage.discover(&scope).await.expect("discover");
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].input, claude_input(dir.path()));
    assert!(!error(usage.fetch(&scope, &accounts[0].input).await).is_empty());
}

#[tokio::test]
async fn claude_account_key_mismatch_is_an_error() {
    let dir = tmp();
    write_creds(dir.path(), "switched-token");
    let api = Api::start(|_| profile("new-account", "org", None)).await;
    let mut input = claude_input(dir.path());
    input["accountKey"] = json!("old-account.org");
    let report = source(&api).fetch(&global(dir.path(), &[]), &input).await;
    assert_eq!(
        error(report),
        "This Claude login now belongs to a different account. Refresh the usage list."
    );
    assert_eq!(api.count("/api/oauth/usage"), 0);
}

// ------------------------------------------------- a rate-limited Claude login

const MINUTE: i64 = 60_000;
const LIMITED_AT: i64 = 1_791_147_600_000; // 2026-10-04T21:00:00Z

fn rate_limited(retry_after: Option<&str>) -> Reply {
    let mut r = reply(
        429,
        json!({ "error": { "type": "rate_limit_error", "message": "Rate limited. Please try again later." } }),
    );
    if let Some(header) = retry_after {
        r.headers.push(("retry-after", header.into()));
    }
    r
}

/// A login and a fake Claude API whose answers the test sets per endpoint.
struct LimitedLogin {
    _dir: tempfile::TempDir,
    dir: PathBuf,
    api: Api,
    clock: TestClock,
    usage: ClaudeUsage,
    usage_answer: Arc<Mutex<Arc<dyn Fn() -> Reply + Send + Sync>>>,
    profile_answer: Arc<Mutex<Arc<dyn Fn() -> Reply + Send + Sync>>>,
}

impl LimitedLogin {
    async fn new(token: &str, random: f64) -> LimitedLogin {
        let dir = tmp();
        write_creds(dir.path(), token);
        let usage_answer: Arc<Mutex<Arc<dyn Fn() -> Reply + Send + Sync>>> =
            Arc::new(Mutex::new(Arc::new(|| reply(200, claude_response()))));
        let profile_answer: Arc<Mutex<Arc<dyn Fn() -> Reply + Send + Sync>>> =
            Arc::new(Mutex::new(Arc::new(|| {
                profile("limited-account", "org", Some("limited@example.test"))
            })));
        let (u, p) = (usage_answer.clone(), profile_answer.clone());
        let api = Api::start(move |call| {
            let answer = if call.path == "/api/oauth/usage" {
                u.lock().expect("usage").clone()
            } else {
                p.lock().expect("profile").clone()
            };
            answer()
        })
        .await;
        let clock = TestClock::at(LIMITED_AT);
        let usage = ClaudeUsage::with(api.base.clone(), None, clock.clock())
            .with_random(Arc::new(move || random));
        LimitedLogin {
            dir: dir.path().to_path_buf(),
            _dir: dir,
            api,
            clock,
            usage,
            usage_answer,
            profile_answer,
        }
    }

    fn answer_usage(&self, answer: impl Fn() -> Reply + Send + Sync + 'static) {
        *self.usage_answer.lock().expect("usage") = Arc::new(answer);
    }

    fn answer_profile(&self, answer: impl Fn() -> Reply + Send + Sync + 'static) {
        *self.profile_answer.lock().expect("profile") = Arc::new(answer);
    }

    fn scope(&self) -> UsageScope {
        global(&self.dir, &[("CLAUDE_CONFIG_DIR", &s(&self.dir))])
    }

    async fn fetch(&self) -> UsageReport {
        self.fetch_input(&claude_input(&self.dir)).await
    }

    async fn fetch_input(&self, input: &Value) -> UsageReport {
        self.usage.fetch(&self.scope(), input).await
    }

    async fn discover(&self) -> Vec<UsageAccount> {
        self.usage.discover(&self.scope()).await.expect("discover")
    }

    fn now(&self) -> i64 {
        self.clock.0.load(Ordering::SeqCst)
    }

    fn rate_limited_report(&self, wait_ms: i64) -> UsageReport {
        UsageReport::Error {
            error: "Rate limited by Claude.".into(),
            retry_at: iso_from_ms((self.now() + wait_ms) as f64),
        }
    }

    fn paths(&self) -> Vec<String> {
        self.api.calls().into_iter().map(|c| c.path).collect()
    }
}

const USAGE: &str = "/api/oauth/usage";
const PROFILE: &str = "/api/oauth/profile";

#[tokio::test]
async fn claude_waits_at_least_five_minutes_whatever_retry_after_says() {
    for header in [
        Some("0"),
        None,
        Some("soon"),
        Some("-30"),
        Some("Sun, 04 Oct 2026 20:00:00 GMT"),
    ] {
        let login = LimitedLogin::new(&format!("retry-after-{header:?}"), 0.0).await;
        login.answer_usage(move || rate_limited(header));
        let expected = login.rate_limited_report(5 * MINUTE);
        assert_eq!(login.fetch().await, expected, "{header:?}");
        assert_eq!(login.paths(), [USAGE]);

        login.clock.advance(5 * MINUTE - 1);
        assert_eq!(login.fetch().await, expected, "{header:?}");
        assert_eq!(login.paths(), [USAGE]);

        login.clock.advance(1);
        login.answer_usage(|| reply(200, claude_response()));
        assert!(matches!(login.fetch().await, UsageReport::Available(_)));
        assert_eq!(login.paths(), [USAGE, USAGE]);
    }
}

#[tokio::test]
async fn claude_honors_a_retry_after_longer_than_the_floor_up_to_one_hour() {
    let login = LimitedLogin::new("retry-after-long", 0.0).await;
    login.answer_usage(|| rate_limited(Some("3233")));
    assert_eq!(login.fetch().await, login.rate_limited_report(3_233_000));
    login.clock.advance(3_233_000 - 1);
    login.fetch().await;
    assert_eq!(login.paths(), [USAGE]);

    login.clock.advance(1);
    login.answer_usage(|| rate_limited(Some("86400")));
    assert_eq!(login.fetch().await, login.rate_limited_report(60 * MINUTE));
}

#[tokio::test]
async fn claude_waits_longer_after_each_429_and_decays_strikes_on_success() {
    let login = LimitedLogin::new("retry-after-escalating", 0.0).await;
    login.answer_usage(|| rate_limited(Some("0")));
    for minutes in [5, 15, 30, 60, 60] {
        assert_eq!(
            login.fetch().await,
            login.rate_limited_report(minutes * MINUTE)
        );
        login.clock.advance(minutes * MINUTE);
    }
    assert_eq!(login.paths(), [USAGE; 5]);

    // One success takes strikes from 4 to 3, so an immediate 429 still waits 60m, not 5m.
    login.answer_usage(|| reply(200, claude_response()));
    assert!(matches!(login.fetch().await, UsageReport::Available(_)));
    login.answer_usage(|| rate_limited(Some("0")));
    assert_eq!(login.fetch().await, login.rate_limited_report(60 * MINUTE));
    login.clock.advance(60 * MINUTE);

    // Four successes in a row take strikes back to 0: the next 429 waits 5m.
    login.answer_usage(|| reply(200, claude_response()));
    for _ in 0..4 {
        assert!(matches!(login.fetch().await, UsageReport::Available(_)));
    }
    login.answer_usage(|| rate_limited(Some("0")));
    assert_eq!(login.fetch().await, login.rate_limited_report(5 * MINUTE));
}

#[tokio::test]
async fn claude_adds_positive_jitter_to_429_waits_within_the_hour_cap() {
    let login = LimitedLogin::new("retry-after-jitter", 0.5).await;
    login.answer_usage(|| rate_limited(Some("0")));
    // 5m + 0.5 * min(5m * 0.2, 2m) = 5m + 30s
    assert_eq!(
        login.fetch().await,
        login.rate_limited_report(5 * MINUTE + 30_000)
    );
    login.clock.advance(5 * MINUTE + 30_000);
    // 15m + 0.5 * min(15m * 0.2, 2m) = 15m + 60s
    assert_eq!(
        login.fetch().await,
        login.rate_limited_report(15 * MINUTE + 60_000)
    );
    login.clock.advance(15 * MINUTE + 60_000);
    // 30m + 0.5 * 2m = 30m + 60s
    assert_eq!(
        login.fetch().await,
        login.rate_limited_report(30 * MINUTE + 60_000)
    );
    login.clock.advance(30 * MINUTE + 60_000);
    // 60m stays capped at 60m.
    assert_eq!(login.fetch().await, login.rate_limited_report(60 * MINUTE));
}

#[tokio::test]
async fn claude_keeps_waiting_after_claude_code_refreshes_the_token() {
    let login = LimitedLogin::new("retry-after-before-rotation", 0.0).await;
    let accounts = login.discover().await;
    assert_eq!(accounts[0].key, "limited-account.org");
    login.answer_usage(|| rate_limited(Some("0")));
    assert!(matches!(
        login.fetch_input(&accounts[0].input).await,
        UsageReport::Error { .. }
    ));
    assert_eq!(login.paths(), [PROFILE, USAGE]);

    write_creds(&login.dir, "retry-after-after-rotation");
    assert_eq!(login.discover().await[0].key, accounts[0].key);
    login.clock.advance(MINUTE);
    assert_eq!(
        login.fetch_input(&accounts[0].input).await,
        login.rate_limited_report(4 * MINUTE)
    );
    assert_eq!(login.paths(), [PROFILE, USAGE]);
}

#[tokio::test]
async fn claude_waits_after_the_profile_api_answers_429() {
    let login = LimitedLogin::new("retry-after-profile", 0.0).await;
    login.answer_profile(|| rate_limited(Some("0")));
    let accounts = login.discover().await;
    assert_eq!(login.paths(), [PROFILE]);

    login.clock.advance(MINUTE);
    assert_eq!(
        login.fetch_input(&accounts[0].input).await,
        login.rate_limited_report(4 * MINUTE)
    );
    login.discover().await;
    assert_eq!(login.paths(), [PROFILE]);

    login.clock.advance(4 * MINUTE);
    login.answer_profile(|| profile("limited-account", "org", Some("limited@example.test")));
    let known = login.discover().await;
    assert_eq!(known[0].key, "limited-account.org");
    assert!(matches!(
        login.fetch_input(&known[0].input).await,
        UsageReport::Available(_)
    ));
}

#[tokio::test]
async fn claude_answers_429_from_the_profile_check_with_the_same_wait() {
    let login = LimitedLogin::new("retry-after-verify", 0.0).await;
    let accounts = login.discover().await;
    // The cached profile expires after a day, so fetching verifies the login again.
    login.clock.advance(24 * 60 * MINUTE);
    login.answer_profile(|| rate_limited(Some("0")));
    assert_eq!(
        login.fetch_input(&accounts[0].input).await,
        login.rate_limited_report(5 * MINUTE)
    );
    assert_eq!(login.paths(), [PROFILE, PROFILE]);
}

#[tokio::test]
async fn claude_offline_session_requires_a_verified_current_token() {
    let login = LimitedLogin::new("cold", 0.0).await;
    let mut scope = session("claude", &[("CLAUDE_CONFIG_DIR", &s(&login.dir))]);
    if let ScopeKind::Session { offline, .. } = &mut scope.kind {
        *offline = true;
    }
    let discover = || login.usage.discover(&scope);
    assert!(discover().await.expect("cold").is_empty());
    assert!(login.paths().is_empty());
    let online = login.discover().await;
    assert_eq!(discover().await.expect("warm")[0].key, online[0].key);
    write_creds(&login.dir, "switched");
    assert!(discover().await.expect("switched").is_empty());
    assert_eq!(login.paths(), [PROFILE]);
}

#[tokio::test]
async fn claude_uses_local_account_ids_without_calling_the_profile_api() {
    let dir = tmp();
    let write = |token: &str, account: &str, org: &str| {
        write_json(
            &dir.path().join(".credentials.json"),
            json!({ "claudeAiOauth": {
                "accessToken": token,
                "refreshToken": "rt",
                "subscriptionType": "max",
                "rateLimitTier": "default_claude_max_20x",
                "accountUuid": account,
                "organizationUuid": org,
            }}),
        );
    };
    write("local-uuid-token-1", "acct-local-1", "org-local-1");
    let api = Api::start(|call| match call.path.as_str() {
        "/api/oauth/profile" => profile("acct-local-1", "org-local-1", Some("local@example.test")),
        _ => reply(200, claude_response()),
    })
    .await;
    let clock = TestClock::at(1_796_630_400_000); // 2026-12-07T08:00:00Z
    let usage = source_with(&api, None, clock.clock());
    let scope = global(dir.path(), &[("CLAUDE_CONFIG_DIR", &s(dir.path()))]);
    let paths = || api.calls().into_iter().map(|c| c.path).collect::<Vec<_>>();

    // Discovery reads the ids from the login, with no HTTP call.
    let accounts = usage.discover(&scope).await.expect("discover");
    assert_eq!(accounts[0].key, "acct-local-1.org-local-1");
    assert_eq!(accounts[0].input["accountKey"], "acct-local-1.org-local-1");
    assert_eq!(accounts[0].label, None);
    assert!(paths().is_empty());

    // The first fetch verifies the login once, then reads usage.
    let first = usage.fetch(&scope, &accounts[0].input).await;
    assert!(matches!(first, UsageReport::Available(_)));
    assert_eq!(paths(), [PROFILE, USAGE]);

    // Discovery now labels the account from that profile, still with no HTTP call.
    let rediscovered = usage.discover(&scope).await.expect("discover");
    assert_eq!(rediscovered[0].key, "acct-local-1.org-local-1");
    assert_eq!(rediscovered[0].label.as_deref(), Some("local@example.test"));
    assert_eq!(paths(), [PROFILE, USAGE]);

    // Fetches over the next day only read usage.
    clock.advance(15 * MINUTE);
    usage.fetch(&scope, &accounts[0].input).await;
    clock.advance(20 * 60 * MINUTE);
    usage.fetch(&scope, &accounts[0].input).await;
    assert_eq!(paths(), [PROFILE, USAGE, USAGE, USAGE]);

    // A switched login is caught from its ids, with no call.
    write("local-uuid-token-2", "acct-local-2", "org-local-2");
    assert_eq!(
        error(usage.fetch(&scope, &accounts[0].input).await),
        "This Claude login now belongs to a different account. Refresh the usage list."
    );
    assert_eq!(paths().len(), 4);
}

#[tokio::test]
async fn claude_rereads_a_refreshed_login_at_the_original_locator() {
    let dir = tmp();
    write_json(
        &dir.path().join(".credentials.json"),
        json!({ "claudeAiOauth": { "accessToken": "expiring-token", "expiresAt": 0 } }),
    );
    let api = Api::start(|_| panic!("expired token must not fetch")).await;
    let usage = source(&api);
    let scope = global(dir.path(), &[("CLAUDE_CONFIG_DIR", &s(dir.path()))]);
    let accounts = usage.discover(&scope).await.expect("discover");
    assert_eq!(
        usage.fetch(&scope, &accounts[0].input).await,
        UsageReport::Unavailable {
            problem: UsageProblem::Expired {
                expires_at: "1970-01-01T00:00:00.000Z".into(),
                refreshed_by: Some("claude".into()),
            },
        }
    );
    write_creds(dir.path(), "rotated-token");
    api.set(|call| {
        assert_eq!(call.header("authorization"), "Bearer rotated-token");
        reply(200, claude_response())
    });
    let report = usage.fetch(&scope, &accounts[0].input).await;
    assert!(matches!(report, UsageReport::Available(_)));
}

// ---------------------------------------------------------------- usage.test.ts: scopes

#[tokio::test]
async fn claude_session_discovery_reads_only_its_home_and_excludes_foreign_sessions() {
    let home = tmp();
    let home_s = s(home.path());
    write_creds(home.path(), "scoped-unique-token");
    let api = Api::start(|_| profile("session-account", "org", Some("session@example.test"))).await;
    let usage = source(&api);
    let base = [
        ("HOME", home_s.as_str()),
        ("CLAUDE_CONFIG_DIR", home_s.as_str()),
    ];
    let accounts = usage
        .discover(&session("claude", &base))
        .await
        .expect("discover");
    let mut input = claude_input(home.path());
    input["accountKey"] = json!("session-account.org");
    assert_eq!(
        accounts,
        vec![UsageAccount {
            key: "session-account.org".into(),
            label: Some("session@example.test".into()),
            harness: Some("Claude".into()),
            provider: Some("claude".into()),
            input,
        }]
    );
    usage
        .discover(&session("claude", &base))
        .await
        .expect("discover");
    let paths: Vec<String> = api.calls().into_iter().map(|c| c.path).collect();
    assert_eq!(paths, vec!["/api/oauth/profile".to_string()]);
    for extra in [
        ("CLAUDE_CODE_USE_BEDROCK", "1"),
        ("CLAUDE_CODE_USE_VERTEX", "1"),
        ("CLAUDE_CODE_USE_FOUNDRY", "true"),
        ("ANTHROPIC_BASE_URL", "https://other.test"),
    ] {
        let mut pairs = base.to_vec();
        pairs.push(extra);
        let accounts = usage
            .discover(&session("claude", &pairs))
            .await
            .expect("discover");
        assert!(accounts.is_empty(), "{extra:?}");
    }
    // The official endpoint, with a trailing slash, is not foreign.
    let mut pairs = base.to_vec();
    pairs.push(("ANTHROPIC_BASE_URL", "https://API.anthropic.com/ "));
    assert_eq!(
        usage
            .discover(&session("claude", &pairs))
            .await
            .expect("discover")
            .len(),
        1
    );
    assert!(
        usage
            .discover(&session("codex", &base))
            .await
            .expect("discover")
            .is_empty()
    );
    let missing = format!("{home_s}/missing");
    assert!(
        usage
            .discover(&session(
                "claude",
                &[("HOME", &home_s), ("CLAUDE_CONFIG_DIR", &missing)]
            ))
            .await
            .expect("discover")
            .is_empty()
    );
}

#[tokio::test]
async fn configured_launch_selects_claude_home_and_suppresses_foreign_auth() {
    let home = tmp();
    let path = s(home.path());
    write_creds(&home.path().join(".claude"), "configured-token");
    let api = Api::start(|_| profile("configured", "org", None)).await;
    let usage = source(&api);
    let mut scope = session("claude", &[("HOME", "/unused")]);
    scope.launch = launch("claude", &[], &[("HOME", &path)]);
    let found = usage.discover(&scope).await.expect("discover");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].key, "configured.org");
    scope.env = env(&[("HOME", &path)]);
    scope.launch = launch(
        "claude",
        &[],
        &[("ANTHROPIC_BASE_URL", "https://other.test")],
    );
    assert!(usage.discover(&scope).await.expect("discover").is_empty());
}

#[tokio::test]
async fn claude_session_home_falls_back_to_the_scope_home() {
    let home = tmp();
    write_creds(&home.path().join(".claude"), "fallback-home-token");
    let api = Api::start(|_| profile("a", "o", None)).await;
    let mut scope = session("claude", &[]);
    scope.home = home.path().to_path_buf();
    let accounts = source(&api).discover(&scope).await.expect("discover");
    assert_eq!(
        accounts[0].input["route"]["path"],
        json!(format!("{}/.claude/.credentials.json", s(home.path())))
    );
}

#[tokio::test]
async fn claude_session_keychain_input_keeps_its_config_dir_locator_through_fetch() {
    let config_dir = "/fixture/work";
    let service = hashed_service(config_dir);
    let kc = keychain_token("scoped-keychain-fixture");
    let api = Api::start(|call| match call.path.as_str() {
        "/api/oauth/profile" => profile("keychain-scoped", "org", None),
        _ => reply(200, claude_response()),
    })
    .await;
    let usage = source_with(&api, Some(kc.clone()), Arc::new(system_now_ms));
    let scope = session(
        "claude",
        &[
            ("HOME", "/fixture"),
            ("USER", "fixture-user"),
            ("CLAUDE_CONFIG_DIR", config_dir),
        ],
    );
    let accounts = usage.discover(&scope).await.expect("discover");
    assert_eq!(accounts.len(), 1);
    assert_eq!(
        accounts[0].input["route"],
        json!({ "store": "keychain", "service": service, "account": "fixture-user" })
    );
    let elsewhere = global(
        Path::new("/fixture"),
        &[("CLAUDE_CONFIG_DIR", "/somewhere-else")],
    );
    let report = usage.fetch(&elsewhere, &accounts[0].input).await;
    assert!(matches!(report, UsageReport::Available(_)));
    assert_eq!(
        *kc.reads.lock().expect("reads"),
        vec![format!("{service}:fixture-user"); 3]
    );
}

#[tokio::test]
async fn claude_securestorage_config_dir_overrides_config_dir_for_the_keychain() {
    let secure_dir = "/fixture/secure-storage";
    let expected = hashed_service(secure_dir);
    let wanted = expected.clone();
    let kc = keychain(move |service, _| {
        if service == wanted {
            Some(json!({ "claudeAiOauth": { "accessToken": "secure-storage-token" } }))
        } else if service == SERVICE {
            Some(json!({ "claudeAiOauth": { "accessToken": "plain-keychain-token" } }))
        } else {
            None
        }
    });
    let api = Api::start(|call| {
        let uuid = if call.header("authorization") == "Bearer secure-storage-token" {
            "secure-acct"
        } else {
            "plain-acct"
        };
        profile(uuid, "org", None)
    })
    .await;
    let usage = source_with(&api, Some(kc.clone()), Arc::new(system_now_ms));
    let base = [
        ("HOME", "/fixture"),
        ("USER", "fixture-user"),
        ("CLAUDE_CONFIG_DIR", "/fixture/other-config"),
    ];

    let mut pairs = base.to_vec();
    pairs.push(("CLAUDE_SECURESTORAGE_CONFIG_DIR", secure_dir));
    let overridden = usage
        .discover(&session("claude", &pairs))
        .await
        .expect("discover");
    assert_eq!(overridden.len(), 1);
    assert_eq!(overridden[0].key, "secure-acct.org");
    assert_eq!(
        overridden[0].input["route"],
        json!({ "store": "keychain", "service": expected, "account": "fixture-user" })
    );

    let mut pairs = base.to_vec();
    pairs.push(("CLAUDE_SECURESTORAGE_CONFIG_DIR", ""));
    let plain = usage
        .discover(&session("claude", &pairs))
        .await
        .expect("discover");
    assert_eq!(plain.len(), 1);
    assert_eq!(plain[0].key, "plain-acct.org");
    assert_eq!(
        plain[0].input["route"],
        json!({ "store": "keychain", "service": SERVICE, "account": "fixture-user" })
    );
    let reads = kc.reads.lock().expect("reads").clone();
    assert!(reads.iter().any(|r| r.starts_with(&format!("{expected}:"))));
    assert!(reads.iter().any(|r| r.starts_with(&format!("{SERVICE}:"))));
}

#[tokio::test]
async fn claude_suppresses_local_credentials_for_env_tokens_and_wrappers_but_keeps_profiles() {
    let home = tmp();
    let home_s = s(home.path());
    let default_dir = home.path().join(".claude");
    let custom_dir = home.path().join("work-profile");
    let custom_s = s(&custom_dir);
    write_creds(&default_dir, "default-disk-token");
    write_creds(&custom_dir, "work-profile-token");
    let api = Api::start(|call| {
        let id = if call.header("authorization").contains("work-profile") {
            "work-account"
        } else {
            "default-account"
        };
        profile(id, "org", Some(&format!("{id}@example.test")))
    })
    .await;
    let usage = source(&api);

    // Baseline: default binary and custom CLAUDE_CONFIG_DIR profile both work.
    let mut scope = session(
        "claude",
        &[("HOME", &home_s), ("CLAUDE_CONFIG_DIR", &custom_s)],
    );
    scope.launch = launch(
        "/opt/claude-nightly/claude",
        &[],
        &[("HOME", &home_s), ("CLAUDE_CONFIG_DIR", &custom_s)],
    );
    let accounts = usage.discover(&scope).await.expect("discover");
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].key, "work-account.org");
    assert_eq!(
        accounts[0].label.as_deref(),
        Some("work-account@example.test")
    );

    // Session scope suppresses the disk login for env tokens and wrapper commands.
    type Override<'a> = (Vec<(&'a str, &'a str)>, Option<Launch>);
    let overrides: Vec<Override> = vec![
        (
            vec![("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-setup")],
            None,
        ),
        (vec![("ANTHROPIC_API_KEY", "sk-ant-api03-key")], None),
        (vec![("ANTHROPIC_AUTH_TOKEN", "bearer-proxy-token")], None),
        (
            vec![],
            launch(
                "/opt/homebrew/bin/teamcodex",
                &["run", "--"],
                &[("HOME", &home_s)],
            ),
        ),
        (
            vec![],
            launch(
                "/usr/local/bin/claude-proxy-wrapper",
                &[],
                &[("HOME", &home_s), ("CLAUDE_CONFIG_DIR", &custom_s)],
            ),
        ),
    ];
    for (extra, launch) in overrides {
        let mut pairs = vec![("HOME", home_s.as_str())];
        pairs.extend(extra);
        let mut scope = session("claude", &pairs);
        scope.launch = launch;
        assert!(
            usage.discover(&scope).await.expect("discover").is_empty(),
            "{pairs:?}"
        );
    }

    // Global scope also suppresses the disk login for a wrapper or env token.
    let mut scope = global(home.path(), &[]);
    scope.launch = launch(
        "/opt/homebrew/bin/teamcodex",
        &["run", "--"],
        &[("HOME", &home_s)],
    );
    assert!(usage.discover(&scope).await.expect("discover").is_empty());
    let mut scope = global(home.path(), &[]);
    scope.launch = launch(
        "claude",
        &[],
        &[
            ("HOME", &home_s),
            ("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-setup"),
        ],
    );
    assert!(usage.discover(&scope).await.expect("discover").is_empty());
    for token in [
        ("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-setup"),
        ("ANTHROPIC_API_KEY", "sk-ant-api03-key"),
    ] {
        let scope = global(home.path(), &[("HOME", &home_s), token]);
        assert!(usage.discover(&scope).await.expect("discover").is_empty());
    }

    // A plain `claude.exe` launch is the default binary, not a wrapper; its HOME wins.
    let mut scope = global(Path::new("/unused"), &[]);
    scope.launch = launch("C:\\Tools\\Claude.EXE", &[], &[("HOME", &home_s)]);
    let accounts = usage.discover(&scope).await.expect("discover");
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].key, "default-account.org");
}

// ---------------------------------------------------------------- live

/// Reads the real Claude Code login on this machine and prints the report.
/// `cargo test -p paseo-plugins claude_live -- --ignored --nocapture`
#[tokio::test]
#[ignore = "reads the real Claude login and calls api.anthropic.com"]
async fn claude_live_report() {
    let scope = UsageScope {
        home: dirs::home_dir().expect("home"),
        env: std::env::vars().collect(),
        launch: None,
        kind: ScopeKind::Global,
    };
    let usage = ClaudeUsage::new();
    let accounts = usage.discover(&scope).await.expect("discover");
    println!(
        "accounts: {}",
        serde_json::to_string_pretty(&accounts).expect("json")
    );
    for account in accounts {
        let report = usage.fetch(&scope, &account.input).await;
        println!(
            "{}: {}",
            account.label.as_deref().unwrap_or(&account.key),
            serde_json::to_string_pretty(&report).expect("json")
        );
    }
}
