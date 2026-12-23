//! Translated from `plugins/codex-usage-source/server/keyring-login.test.ts`. Codex is
//! `tests/fixtures/fake_codex.sh`; none of these tests runs a real one.

use std::path::{Path, PathBuf};

use paseo_plugin::usage::{ScopeKind, UsageAccount, UsageReport, UsageScope, UsageSource};

use super::super::CodexUsage;
use super::*;

const FAKE_CODEX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_codex.sh");
const ACCOUNT: &str = "account_read";
const LIMITS: &str = "account_rateLimits_read";
const LIMITS_FAILED: &str = r#""error":{"code":-1,"message":"rate limits unavailable"}"#;
const SIGNED_OUT: &str = r#""result":{"account":null,"requiresOpenaiAuth":true}"#;

fn signed_in() -> String {
    let account = json!({ "type": "chatgpt", "email": "work@example.com", "planType": "pro" });
    format!(r#""result":{}"#, json!({ "account": account }))
}

fn limits_of(account_id: &str) -> String {
    let limits = json!({
        "accountId": account_id,
        "rateLimits": {
            "limitId": "codex",
            "planType": "pro",
            "primary": { "usedPercent": 30, "windowDurationMins": 300, "resetsAt": 1_700_000_000 },
            "secondary": { "usedPercent": 95, "windowDurationMins": 10080 },
            "credits": { "balance": "12.5" },
            "individualLimit": {
                "unit": "credits",
                "limit": "100",
                "used": "25",
                "remainingPercent": 75,
                "resetsAt": 1_700_000_000,
            },
        },
        "rateLimitsByLimitId": {
            "codex": {
                "limitId": "codex",
                "primary": { "usedPercent": 30, "windowDurationMins": 300 },
            },
            "spark": {
                "limitName": "Spark",
                "primary": { "usedPercent": 10, "windowDurationMins": 300 },
            },
        },
    });
    format!(r#""result":{limits}"#)
}

/// A temporary home, and a `codex` signed in to `acct-work` with its answers and log of starts.
struct Fixture {
    root: tempfile::TempDir,
    clock: Arc<Mutex<Duration>>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(root.path().join("home")).expect("mkdir");
        let fixture = Self {
            root,
            clock: Arc::default(),
        };
        fixture.install(fixture.root.path(), "acct-work");
        fixture
    }

    fn install(&self, folder: &Path, account_id: &str) -> PathBuf {
        std::fs::create_dir_all(folder).expect("mkdir");
        let codex = folder.join("codex");
        std::os::unix::fs::symlink(FAKE_CODEX, &codex).expect("symlink");
        std::fs::write(folder.join(ACCOUNT), signed_in()).expect("write");
        std::fs::write(folder.join(LIMITS), limits_of(account_id)).expect("write");
        codex
    }

    fn answer(&self, method: &str, answer: &str) {
        std::fs::write(self.root.path().join(method), answer).expect("write");
    }

    fn codex_home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn source(&self) -> CodexUsage {
        self.source_with(Duration::from_secs(10))
    }

    fn source_with(&self, timeout: Duration) -> CodexUsage {
        let (start, clock) = (Instant::now(), self.clock.clone());
        let now = move || start + *lock(&clock);
        CodexUsage::new("http://unused.invalid")
            .with_keyring(KeyringLogins::new(Box::new(now), timeout))
    }

    fn at(&self, ms: u64) {
        *lock(&self.clock) = Duration::from_millis(ms);
    }

    fn session(&self) -> UsageScope {
        self.session_of(&self.root.path().join("codex"))
    }

    fn session_of(&self, command: &Path) -> UsageScope {
        let mut env = BTreeMap::from([
            ("CODEX_HOME".to_owned(), text(&self.codex_home())),
            ("HOME".to_owned(), text(self.root.path())),
        ]);
        let scope_env = env.clone();
        env.insert("PATH".into(), std::env::var("PATH").expect("PATH"));
        UsageScope {
            home: self.root.path().into(),
            env: scope_env,
            launch: Some(Launch {
                command: text(command),
                args: vec![],
                env,
            }),
            kind: ScopeKind::Session {
                provider: "codex".into(),
                model: None,
                offline: false,
            },
        }
    }

    /// `pid home args` of every start.
    fn starts(&self) -> Vec<String> {
        starts(self.root.path())
    }
}

fn starts(folder: &Path) -> Vec<String> {
    let log = std::fs::read_to_string(folder.join("starts.log")).unwrap_or_default();
    log.lines().map(str::to_owned).collect()
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

async fn discover(source: &CodexUsage, scope: &UsageScope) -> Vec<UsageAccount> {
    source.discover(scope).await.expect("discover")
}

fn keys(accounts: &[UsageAccount]) -> Vec<&str> {
    accounts.iter().map(|a| a.key.as_str()).collect()
}

fn plan(report: &UsageReport) -> Option<&str> {
    match report {
        UsageReport::Available(report) => report.plan_label.as_deref(),
        other => panic!("expected an available report, got {other:?}"),
    }
}

fn failure(error: &str) -> UsageReport {
    UsageReport::Error {
        error: error.into(),
        retry_at: None,
    }
}

#[tokio::test]
async fn a_login_in_auth_json_is_read_without_starting_codex() {
    let f = Fixture::new();
    let path = f.codex_home().join("auth.json");
    let auth = json!({ "tokens": { "access_token": "file-token", "account_id": "acct-file" } });
    std::fs::write(&path, auth.to_string()).expect("write");

    let accounts = discover(&f.source(), &f.session()).await;

    assert_eq!(keys(&accounts), ["acct-file"]);
    assert_eq!(
        accounts[0].input,
        json!({ "route": { "store": "codex", "path": text(&path) } })
    );
    assert!(f.starts().is_empty());
}

#[tokio::test]
async fn without_auth_json_the_account_and_its_limits_come_from_one_app_server() {
    let f = Fixture::new();
    let (source, scope) = (f.source(), f.session());

    let accounts = discover(&source, &scope).await;
    assert_eq!(keys(&accounts), ["acct-work"]);
    let account = &accounts[0];
    assert_eq!(account.label.as_deref(), Some("work@example.com"));
    assert_eq!(account.harness.as_deref(), Some("Codex"));
    assert_eq!(account.provider.as_deref(), Some("codex"));
    assert_eq!(account.input["route"]["store"], "codex-app-server");
    assert_eq!(account.input["route"]["accountKey"], "acct-work");

    let UsageReport::Available(report) = source.fetch(&scope, &account.input).await else {
        panic!("expected an available report");
    };
    assert_eq!(report.plan_label.as_deref(), Some("pro"));
    let windows: Vec<_> = report
        .windows
        .iter()
        .map(|w| (w.id.as_str(), w.used_pct, w.remaining_pct))
        .collect();
    assert_eq!(
        windows,
        [
            ("five_hour", Some(30.0), Some(70.0)),
            ("weekly", Some(95.0), Some(5.0)),
            ("limit:spark:five_hour", Some(10.0), Some(90.0)),
            ("individual_limit", Some(25.0), Some(75.0)),
        ]
    );
    assert_eq!(
        report.windows[0].resets_at.as_deref(),
        Some("2023-11-14T22:13:20.000Z")
    );
    let balances: Vec<_> = report
        .balances
        .iter()
        .map(|b| (b.id.as_str(), b.used, b.limit, b.remaining))
        .collect();
    assert_eq!(
        balances,
        [
            ("credits", None, None, Some(12.5)),
            (
                "individual_limit_credits",
                Some(25.0),
                Some(100.0),
                Some(75.0)
            ),
        ]
    );
    let starts = f.starts();
    assert_eq!(starts.len(), 1, "{starts:?}");
    let started = format!(" {} app-server", text(&f.codex_home()));
    assert!(starts[0].ends_with(&started), "{starts:?}");
}

#[tokio::test]
async fn a_known_account_is_not_asked_for_again_until_its_limits_are_fetched() {
    let f = Fixture::new();
    let (source, scope) = (f.source(), f.session());
    let first = discover(&source, &scope).await;
    source.fetch(&scope, &first[0].input).await;

    assert_eq!(keys(&discover(&source, &scope).await), ["acct-work"]);
    assert_eq!(f.starts().len(), 1);

    let report = source.fetch(&scope, &first[0].input).await;
    assert_eq!(plan(&report), Some("pro"));
    assert_eq!(f.starts().len(), 2);
}

#[tokio::test]
async fn discovered_limits_are_not_kept_for_a_later_fetch() {
    let f = Fixture::new();
    let (source, scope) = (f.source(), f.session());
    let found = discover(&source, &scope).await;
    f.at(15_000);
    source.fetch(&scope, &found[0].input).await;
    assert_eq!(f.starts().len(), 2);
}

#[tokio::test]
async fn scopes_discovered_together_share_one_app_server() {
    let f = Fixture::new();
    let (source, scope) = (f.source(), f.session());
    let (a, b) = tokio::join!(discover(&source, &scope), discover(&source, &scope));
    assert_eq!(a, b);
    assert_eq!(keys(&a), ["acct-work"]);
    assert_eq!(f.starts().len(), 1);
}

#[tokio::test]
async fn offline_discovery_never_starts_codex() {
    let f = Fixture::new();
    let mut scope = f.session();
    scope.kind = ScopeKind::Session {
        provider: "codex".into(),
        model: None,
        offline: true,
    };
    assert!(discover(&f.source(), &scope).await.is_empty());
    assert!(f.starts().is_empty());
}

#[tokio::test]
async fn a_signed_out_codex_shows_no_account() {
    let f = Fixture::new();
    f.answer(ACCOUNT, SIGNED_OUT);
    assert!(discover(&f.source(), &f.session()).await.is_empty());
    assert_eq!(f.starts().len(), 1);
}

#[tokio::test]
async fn an_account_whose_limits_cannot_be_read_reports_the_error() {
    let f = Fixture::new();
    f.answer(LIMITS, LIMITS_FAILED);
    let (source, scope) = (f.source(), f.session());
    let accounts = discover(&source, &scope).await;
    assert_eq!(accounts[0].label.as_deref(), Some("work@example.com"));
    assert_eq!(
        source.fetch(&scope, &accounts[0].input).await,
        failure("rate limits unavailable")
    );
}

#[tokio::test]
async fn another_account_is_never_reported_under_the_previous_one() {
    let f = Fixture::new();
    let (source, scope) = (f.source(), f.session());
    let previous = discover(&source, &scope).await;
    source.fetch(&scope, &previous[0].input).await;
    f.answer(LIMITS, &limits_of("acct-other"));

    assert_eq!(
        source.fetch(&scope, &previous[0].input).await,
        failure("Codex is signed in to another account")
    );
    assert_eq!(keys(&discover(&source, &scope).await), ["acct-other"]);
}

#[tokio::test]
async fn a_limits_error_does_not_change_which_account_a_login_is() {
    let f = Fixture::new();
    let (source, scope) = (f.source(), f.session());
    let first = discover(&source, &scope).await;
    source.fetch(&scope, &first[0].input).await;

    f.answer(LIMITS, LIMITS_FAILED);
    assert_eq!(
        source.fetch(&scope, &first[0].input).await,
        failure("rate limits unavailable")
    );
    assert_eq!(keys(&discover(&source, &scope).await), ["acct-work"]);

    f.answer(LIMITS, &limits_of("acct-work"));
    let report = source.fetch(&scope, &first[0].input).await;
    assert_eq!(plan(&report), Some("pro"));
}

#[tokio::test]
async fn a_login_first_seen_without_an_account_id_fetches_once_its_limits_can_be_read() {
    let f = Fixture::new();
    f.answer(LIMITS, LIMITS_FAILED);
    let (source, scope) = (f.source(), f.session());
    let first = discover(&source, &scope).await;
    source.fetch(&scope, &first[0].input).await;

    f.answer(LIMITS, &limits_of("acct-work"));
    let report = source.fetch(&scope, &first[0].input).await;
    assert_eq!(plan(&report), Some("pro"));
    assert_eq!(keys(&discover(&source, &scope).await), ["acct-work"]);
}

#[tokio::test]
async fn a_remembered_answer_is_asked_for_again_once_it_is_old() {
    let f = Fixture::new();
    let (source, scope) = (f.source(), f.session());
    f.answer(ACCOUNT, SIGNED_OUT);
    assert!(discover(&source, &scope).await.is_empty());

    f.answer(ACCOUNT, &signed_in());
    f.at(59_999);
    assert!(discover(&source, &scope).await.is_empty());
    f.at(60_000);
    assert_eq!(keys(&discover(&source, &scope).await), ["acct-work"]);

    f.answer(ACCOUNT, SIGNED_OUT);
    f.at(359_999);
    assert_eq!(keys(&discover(&source, &scope).await), ["acct-work"]);
    f.at(360_000);
    assert!(discover(&source, &scope).await.is_empty());
}

#[tokio::test]
async fn each_codex_launch_reports_and_fetches_its_own_login() {
    let f = Fixture::new();
    let folder = f.root.path().join("other");
    let other = f.session_of(&f.install(&folder, "acct-other"));
    let (source, scope) = (f.source(), f.session());
    let first = discover(&source, &scope).await;
    source.fetch(&scope, &first[0].input).await;

    let second = discover(&source, &other).await;
    let report = source.fetch(&scope, &first[0].input).await;

    assert_eq!(keys(&second), ["acct-other"]);
    assert_eq!(plan(&report), Some("pro"));
    assert_eq!(f.starts().len(), 2);
    assert_eq!(starts(&folder).len(), 1);
}

#[tokio::test]
async fn a_login_whose_launch_is_forgotten_has_to_be_discovered_again() {
    let f = Fixture::new();
    let scope = f.session();
    let accounts = discover(&f.source(), &scope).await;
    assert_eq!(
        f.source().fetch(&scope, &accounts[0].input).await,
        failure("Codex launch no longer exists")
    );
    assert_eq!(f.starts().len(), 1);
}

#[tokio::test]
async fn an_app_server_that_never_answers_is_stopped() {
    let f = Fixture::new();
    f.answer("hang", "");
    let source = f.source_with(Duration::from_secs(2));

    assert!(discover(&source, &f.session()).await.is_empty());

    let started = f.starts();
    let pid = started[0].split(' ').next().expect("pid").to_owned();
    let pid = rustix::process::Pid::from_raw(pid.parse().expect("number")).expect("pid");
    let gone = async {
        while rustix::process::test_kill_process(pid).is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), gone)
        .await
        .expect("codex still runs");
}

#[tokio::test]
async fn a_codex_that_is_not_installed_shows_no_account() {
    let f = Fixture::new();
    let missing = f.session_of(&f.root.path().join("missing/codex"));
    assert!(discover(&f.source(), &missing).await.is_empty());
}

/// Not in TypeScript: `[agents.providers.codex]` can name the native adapter's whole command, or
/// pick the binary with `CODEX_PATH`. All of these are the same Codex, asked once.
#[tokio::test]
async fn every_way_to_configure_one_codex_asks_it_once() {
    let f = Fixture::new();
    let (source, mut scope) = (f.source(), f.session());
    discover(&source, &scope).await;
    let launch = scope.launch.as_mut().expect("launch");
    launch.args = vec!["app-server".into()];
    assert_eq!(keys(&discover(&source, &scope).await), ["acct-work"]);
    let launch = scope.launch.as_mut().expect("launch");
    launch
        .env
        .insert("CODEX_PATH".into(), text(&f.root.path().join("codex")));
    launch.command = "codex".into();
    assert_eq!(keys(&discover(&source, &scope).await), ["acct-work"]);
    assert_eq!(f.starts().len(), 1);
}
