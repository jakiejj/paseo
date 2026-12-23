//! A Codex login kept outside `auth.json`, such as in the OS keyring. Only Codex can read it, so
//! its account and limits come from a short-lived `codex app-server`. Port of
//! `plugins/codex-usage-source/server/keyring-login.ts`.
//!
//! TypeScript hands the limits a discovery read to the fetch that follows it on the account. A
//! Rust source has no field for that, so they wait here and the next fetch takes them.

use std::collections::{BTreeMap, HashMap};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use paseo_core::lock;
use paseo_plugin::usage::Launch;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};

use super::auth::hash_account_key;
use crate::external::signal_group;

const ACCOUNT_TTL: Duration = Duration::from_secs(5 * 60);
/// Short, so signing in shows up on the next look.
const SIGNED_OUT_TTL: Duration = Duration::from_secs(60);
const TIMEOUT: Duration = Duration::from_secs(15);
const KILL_AFTER: Duration = Duration::from_secs(2);
/// How long discovered limits wait for their fetch, which starts once every scope is discovered.
const DISCOVERED_FOR: Duration = TIMEOUT;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Account {
    key: String,
    label: Option<String>,
}

/// An account, and the launch that reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    pub key: String,
    pub label: Option<String>,
    pub launch: String,
}

/// The limits Codex reported, in the shape of its usage API, or why it could not read them.
type Limits = Result<Value, String>;

#[derive(Clone)]
struct Reading {
    account: Account,
    limits: Limits,
}

/// What `codex app-server` said; it may not name the account when it cannot read its limits.
struct Answer {
    account_id: Option<String>,
    label: Option<String>,
    limits: Limits,
}

type Pending = Shared<BoxFuture<'static, Result<Option<Reading>, String>>>;

struct KnownLaunch {
    codex_home: String,
    launch: Launch,
    /// `Some(None)` is signed out; `None` has not been asked.
    account: Option<Option<Account>>,
    at: Instant,
    reading: Option<Pending>,
    discovered: Option<(Instant, Reading)>,
}

type Clock = Box<dyn Fn() -> Instant + Send + Sync>;

struct Inner {
    now: Clock,
    timeout: Duration,
    launches: Mutex<HashMap<String, KnownLaunch>>,
}

pub struct KeyringLogins(Arc<Inner>);

impl Default for KeyringLogins {
    fn default() -> Self {
        Self::new(Box::new(Instant::now), TIMEOUT)
    }
}

/// The key of an account Codex has not named.
fn unnamed_key(label: Option<&str>, codex_home: &str) -> String {
    hash_account_key(label.unwrap_or(codex_home))
}

/// What selects the Codex that answers. The rest of its environment differs from agent to agent.
fn launch_id(codex_home: &str, launch: &Launch) -> String {
    hash_account_key(&json!([codex_home, launch.command, launch.args]).to_string())
}

fn account_key(answer: &Answer, previous: Option<&Account>, codex_home: &str) -> String {
    if let Some(id) = answer.account_id.as_ref().filter(|id| !id.is_empty()) {
        return id.clone();
    }
    match previous {
        // An unnamed account with the same email is the one already known, not another one.
        Some(previous) if previous.label == answer.label => previous.key.clone(),
        _ => unnamed_key(answer.label.as_deref(), codex_home),
    }
}

impl Inner {
    /// Asks Codex, or joins the question already asked of the same launch.
    fn ask(self: &Arc<Self>, id: &str, known: &mut KnownLaunch) -> Pending {
        if let Some(pending) = &known.reading {
            return pending.clone();
        }
        let (me, id, launch) = (self.clone(), id.to_owned(), known.launch.clone());
        // Its own task: a caller that gives up must not cut off the others.
        let task = tokio::spawn(async move {
            let answer = read_from_app_server(&launch, me.timeout).await;
            me.record(&id, answer)
        });
        let pending = async move { task.await.unwrap_or_else(|e| Err(e.to_string())) }
            .boxed()
            .shared();
        known.reading = Some(pending.clone());
        pending
    }

    fn record(
        &self,
        id: &str,
        answer: Result<Option<Answer>, String>,
    ) -> Result<Option<Reading>, String> {
        let now = (self.now)();
        let mut launches = lock(&self.launches);
        let known = launches
            .get_mut(id)
            .ok_or("Codex launch no longer exists")?;
        known.at = now;
        known.reading = None;
        known.discovered = None;
        let Some(answer) = answer? else {
            known.account = Some(None);
            return Ok(None);
        };
        let previous = known.account.as_ref().and_then(Option::as_ref);
        let account = Account {
            key: account_key(&answer, previous, &known.codex_home),
            label: answer.label.filter(|label| !label.is_empty()),
        };
        known.account = Some(Some(account.clone()));
        Ok(Some(Reading {
            account,
            limits: answer.limits,
        }))
    }
}

impl KeyringLogins {
    pub fn new(now: Clock, timeout: Duration) -> Self {
        Self(Arc::new(Inner {
            now,
            timeout,
            launches: Mutex::default(),
        }))
    }

    /// The account `launch` is signed in to under `codex_home`. A recent answer is reused;
    /// `offline` never starts Codex.
    pub async fn find(&self, codex_home: &str, mut launch: Launch, offline: bool) -> Option<Login> {
        launch.env.insert("CODEX_HOME".into(), codex_home.into());
        let id = launch_id(codex_home, &launch);
        let named = |account: Option<Account>| {
            account.map(|Account { key, label }| Login {
                key,
                label,
                launch: id.clone(),
            })
        };
        let now = (self.0.now)();
        let pending = {
            let mut launches = lock(&self.0.launches);
            let known = launches.entry(id.clone()).or_insert_with(|| KnownLaunch {
                codex_home: codex_home.into(),
                launch: Launch::default(),
                account: None,
                at: now,
                reading: None,
                discovered: None,
            });
            known.launch = launch;
            if offline {
                return named(known.account.clone().flatten());
            }
            if let Some(account) = &known.account
                && known.reading.is_none()
            {
                let ttl = if account.is_some() {
                    ACCOUNT_TTL
                } else {
                    SIGNED_OUT_TTL
                };
                if now.duration_since(known.at) < ttl {
                    return named(account.clone());
                }
            }
            self.0.ask(&id, known)
        };
        let answer = pending.await;
        let mut launches = lock(&self.0.launches);
        let known = launches.get_mut(&id)?;
        match answer {
            Ok(reading) => {
                let reading = reading?;
                known.discovered = Some(((self.0.now)(), reading.clone()));
                named(Some(reading.account))
            }
            Err(error) => {
                tracing::warn!("could not ask Codex for its login: {error}");
                // A failed read is not a sign-out: keep the account, and leave its limits to
                // the fetch.
                named(known.account.get_or_insert(None).clone())
            }
        }
    }

    /// The limits of the account `find` reported, from the launch it named.
    pub async fn read(&self, id: &str, expected: &str) -> Limits {
        let (codex_home, reading) = {
            let now = (self.0.now)();
            let mut launches = lock(&self.0.launches);
            let known = launches
                .get_mut(id)
                .ok_or("Codex launch no longer exists")?;
            let discovered = known
                .discovered
                .take()
                .filter(|(at, _)| now.duration_since(*at) < DISCOVERED_FOR);
            let reading = match discovered {
                Some((_, reading)) => Ok(reading),
                None => Err(self.0.ask(id, known)),
            };
            (known.codex_home.clone(), reading)
        };
        let Reading { account, limits } = match reading {
            Ok(reading) => reading,
            Err(pending) => pending
                .await?
                .ok_or("Codex is no longer signed in with ChatGPT")?,
        };
        // A login first seen unnamed was listed by its email; the next list names it properly.
        if account.key != expected && unnamed_key(account.label.as_deref(), &codex_home) != expected
        {
            return Err("Codex is signed in to another account".into());
        }
        limits
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountRead {
    account: Option<AccountInfo>,
    workspace_routing: Option<WorkspaceRouting>,
}

#[derive(Deserialize)]
struct AccountInfo {
    #[serde(rename = "type")]
    kind: String,
    email: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceRouting {
    chatgpt_account_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Window {
    used_percent: f64,
    window_duration_mins: Option<f64>,
    resets_at: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    limit_id: Option<String>,
    limit_name: Option<String>,
    plan_type: Option<String>,
    primary: Option<Window>,
    secondary: Option<Window>,
    credits: Option<Credits>,
    individual_limit: Option<IndividualLimit>,
}

#[derive(Deserialize)]
struct Credits {
    balance: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndividualLimit {
    unit: Option<String>,
    limit: Option<String>,
    used: Option<String>,
    remaining_percent: Option<f64>,
    resets_at: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimits {
    rate_limits: Snapshot,
    rate_limits_by_limit_id: Option<BTreeMap<String, Snapshot>>,
    account_id: Option<String>,
}

/// An object without the fields Codex did not report.
fn reported<const N: usize>(fields: [(&str, Value); N]) -> Value {
    let fields = fields.into_iter().filter(|(_, value)| !value.is_null());
    Value::Object(
        fields
            .map(|(k, v)| (k.to_owned(), v))
            .collect::<Map<_, _>>(),
    )
}

fn api_rate_limit(snapshot: &Snapshot) -> Value {
    let window = |window: &Option<Window>| match window {
        None => Value::Null,
        Some(w) => reported([
            ("used_percent", json!(w.used_percent)),
            ("reset_at", json!(w.resets_at)),
            (
                "limit_window_seconds",
                json!(w.window_duration_mins.map(|mins| mins * 60.0)),
            ),
        ]),
    };
    reported([
        ("primary_window", window(&snapshot.primary)),
        ("secondary_window", window(&snapshot.secondary)),
    ])
}

fn api_usage(limits: &RateLimits) -> Value {
    let main = &limits.rate_limits;
    let main_id = main.limit_id.as_deref().unwrap_or("codex");
    let additional: Vec<Value> = limits
        .rate_limits_by_limit_id
        .iter()
        .flatten()
        .filter(|(id, _)| *id != main_id)
        .map(|(id, snapshot)| {
            reported([
                ("metered_feature", json!(id)),
                ("limit_name", json!(snapshot.limit_name)),
                ("rate_limit", api_rate_limit(snapshot)),
            ])
        })
        .collect();
    let spend = main.individual_limit.as_ref().map(|limit| {
        json!({ "individual_limit": reported([
            ("unit", json!(limit.unit)),
            ("used", json!(limit.used)),
            ("limit", json!(limit.limit)),
            ("remaining_percent", json!(limit.remaining_percent)),
            ("reset_at", json!(limit.resets_at)),
        ]) })
    });
    let credits = main.credits.as_ref();
    reported([
        ("plan_type", json!(main.plan_type)),
        ("rate_limit", api_rate_limit(main)),
        ("additional_rate_limits", json!(additional)),
        ("spend_control", json!(spend)),
        (
            "credits",
            json!(credits.map(|c| reported([("balance", json!(c.balance))]))),
        ),
    ])
}

/// One conversation with `codex app-server`, which is stopped however the conversation ends.
async fn read_from_app_server(
    launch: &Launch,
    timeout: Duration,
) -> Result<Option<Answer>, String> {
    let mut server = AppServer::start(launch)?;
    let answer = tokio::time::timeout(timeout, converse(&mut server))
        .await
        .unwrap_or_else(|_| Err("Codex app-server did not answer in time".into()));
    server.stop();
    answer
}

async fn converse(server: &mut AppServer) -> Result<Option<Answer>, String> {
    server
        .request(
            "initialize",
            Some(json!({
                "clientInfo": {
                    "name": "codex_app_server_daemon",
                    "title": "Codex App Server Daemon",
                    "version": "0.0.0",
                },
                "capabilities": { "experimentalApi": true },
            })),
        )
        .await?;
    server.send(&json!({ "method": "initialized" })).await;
    let read: AccountRead = parse(
        server
            .request("account/read", Some(json!({ "refreshToken": false })))
            .await?,
    )?;
    // An API key or cloud provider has no subscription limits.
    let Some(account) = read.account.filter(|account| account.kind == "chatgpt") else {
        return Ok(None);
    };
    let limits = server
        .request("account/rateLimits/read", None)
        .await
        .and_then(parse::<RateLimits>);
    let routed = read.workspace_routing.and_then(|r| r.chatgpt_account_id);
    Ok(Some(Answer {
        account_id: match &limits {
            Ok(limits) => limits.account_id.clone().or(routed),
            Err(_) => routed,
        },
        label: account.email,
        limits: limits.map(|limits| api_usage(&limits)),
    }))
}

fn parse<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|e| format!("Invalid Codex app-server response: {e}"))
}

struct AppServer {
    child: Child,
    group: Option<u32>,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl AppServer {
    fn start(launch: &Launch) -> Result<Self, String> {
        let mut command = tokio::process::Command::new(&launch.command);
        command
            .args(&launch.args)
            .arg("app-server")
            .env_clear()
            .envs(&launch.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|e| format!("{}: {e}", launch.command))?;
        let stdin = child.stdin.take().ok_or("Codex app-server has no stdin")?;
        let stdout = child
            .stdout
            .take()
            .ok_or("Codex app-server has no stdout")?;
        Ok(Self {
            group: child.id(),
            child,
            stdin,
            stdout: BufReader::new(stdout).lines(),
            next_id: 1,
        })
    }

    /// A process that exits early closes its pipe; the exit reports why.
    async fn send(&mut self, message: &Value) {
        let _ = self
            .stdin
            .write_all(format!("{message}\n").as_bytes())
            .await;
    }

    async fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let mut message = json!({ "id": id, "method": method });
        if let Some(params) = params {
            message["params"] = params;
        }
        self.send(&message).await;
        loop {
            let line = tokio::select! {
                biased;
                line = self.stdout.next_line() => line.map_err(|e| e.to_string())?,
                _ = self.child.wait() => None,
            };
            let Some(line) = line else {
                let status = self.child.wait().await.map_err(|e| e.to_string())?;
                return Err(format!("Codex app-server exited with {status}"));
            };
            // Notifications and anything that is not this answer are ignored.
            let Ok(Value::Object(mut answer)) = serde_json::from_str(&line) else {
                continue;
            };
            if answer.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            return match answer.get("error") {
                None => Ok(answer.remove("result").unwrap_or_default()),
                Some(error) => Err(error["message"]
                    .as_str()
                    .unwrap_or("Codex app-server failed")
                    .to_owned()),
            };
        }
    }

    fn stop(self) {
        let Self {
            mut child,
            group,
            stdin,
            ..
        } = self;
        drop(stdin);
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        signal_group(group, false);
        tokio::spawn(async move {
            if tokio::time::timeout(KILL_AFTER, child.wait())
                .await
                .is_err()
            {
                signal_group(group, true);
                let _ = child.kill().await;
            }
        });
    }
}

#[cfg(all(test, unix))]
mod tests;
