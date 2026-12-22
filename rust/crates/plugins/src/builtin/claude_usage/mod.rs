//! Port of `plugins/claude-usage-source`: Claude subscription quota for the Claude Code login.
//!
//! Stores: `$CLAUDE_CONFIG_DIR/.credentials.json` (default `~/.claude`) and, on macOS, the
//! Keychain item. Pi and OMP stores are deferred. The login is read, never written: Claude Code
//! owns token refresh, so an expired or rejected token is reported, not refreshed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use paseo_plugin::usage::{
    ScopeKind, UsageAccount, UsageProblem, UsageReport, UsageScope, UsageSource, UsageSourceMeta,
};
use paseo_plugin::{Plugin, PluginInfo};
use serde_json::Value;
use sha2::{Digest, Sha256};

mod json;
pub mod keychain;
mod report;
mod store;

#[cfg(test)]
mod tests;

pub use keychain::{Keychain, SecurityKeychain, SecurityRunner, default_keychain};
pub(crate) use report::tone_from_used_pct;
use store::{Credentials, Env, Route, UsageInput};

pub const API_BASE: &str = "https://api.anthropic.com";
const OAUTH_BETA: &str = "oauth-2025-04-20";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// A profile names the account a token belongs to, which changes only on a new login, and every
/// profile call counts against the same OAuth rate limit as usage.
const PROFILE_TTL_MS: i64 = 24 * 60 * 60_000;
const PROFILE_CACHE_LIMIT: usize = 128;
/// How long the engine keeps a usage reading before asking the OAuth API again.
pub const CACHE_TTL_MS: u64 = 15 * 60_000;
/// After a 429 a login waits before either OAuth endpoint is called for it again. The wait belongs
/// to the login's locator, not its token: Claude Code refreshes the token on its own, and a fresh
/// token must not end the wait. Each 429 in a row waits longer, from five minutes up to an hour,
/// because the API often sends `Retry-After: 0` or nothing. A longer `Retry-After` wins, within
/// the same hour cap. Positive jitter keeps daemons from retrying in lockstep. Each successful
/// usage read takes one strike off, so `429 -> OK -> 429` does not start over at five minutes.
const WAIT_FLOOR_MS: [f64; 4] = [
    5.0 * 60_000.0,
    15.0 * 60_000.0,
    30.0 * 60_000.0,
    60.0 * 60_000.0,
];
const MAX_WAIT_MS: f64 = 60.0 * 60_000.0;
const JITTER_RATIO: f64 = 0.2;
const MAX_JITTER_MS: f64 = 2.0 * 60_000.0;
const ICON: &str = include_str!("../../../../../../plugins/claude-usage-source/icon.svg");

/// Milliseconds since the Unix epoch.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;
/// A sample in `[0, 1)`, for retry jitter.
pub type Random = Arc<dyn Fn() -> f64 + Send + Sync>;

struct P;

impl Plugin for P {
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: "claude-usage".into(),
            name: "Claude usage".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    fn usage_sources(&self) -> Vec<Arc<dyn UsageSource>> {
        vec![Arc::new(ClaudeUsage::new())]
    }
}

pub fn plugin() -> Arc<dyn Plugin> {
    Arc::new(P)
}

pub(crate) fn sha256_hex(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Who an OAuth token belongs to, per `/api/oauth/profile`.
#[derive(Debug, Clone, PartialEq)]
enum Identity {
    Account {
        key: String,
        label: Option<String>,
    },
    /// 401 or 403.
    Rejected(u16),
}

/// Why an OAuth call gave no answer.
#[derive(Debug, Clone, PartialEq)]
enum CallError {
    /// The login waits after a 429 until this epoch ms.
    RateLimited(f64),
    Failed(String),
}

impl From<String> for CallError {
    fn from(message: String) -> Self {
        CallError::Failed(message)
    }
}

/// A profile request's failure, before the 429 is recorded against the login.
#[derive(Debug, Clone)]
enum ProfileError {
    TooManyRequests(Option<String>),
    Failed(String),
}

type ProfileFuture = Shared<BoxFuture<'static, Result<Identity, ProfileError>>>;

struct CachedProfile {
    at: i64,
    id: u64,
    result: ProfileFuture,
}

struct LoginWait {
    until: f64,
    /// 429 pressure, `1..=WAIT_FLOOR_MS.len()`, less one per successful usage read.
    strikes: usize,
}

#[derive(Default)]
struct State {
    /// Login locator hash → its wait after a 429.
    waits: HashMap<String, LoginWait>,
    // Only online discovery may fall back to a previously verified login during an outage.
    known: HashMap<String, Identity>,
    /// Token hash → profile lookup, oldest first; in-flight lookups are shared.
    profiles: Vec<(String, CachedProfile)>,
}

enum UsageCall {
    Ok(Value),
    Rejected(u16),
}

/// The `claude` usage source.
pub struct ClaudeUsage {
    api_base: String,
    http: reqwest::Client,
    keychain: Option<Arc<dyn Keychain>>,
    clock: Clock,
    random: Random,
    state: Mutex<State>,
    next_profile_id: AtomicU64,
}

impl Default for ClaudeUsage {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeUsage {
    pub fn new() -> Self {
        Self::with(API_BASE.into(), default_keychain(), Arc::new(system_now_ms))
    }

    /// `api_base` without a trailing slash; `keychain` is `None` where Claude Code does not use one.
    pub fn with(api_base: String, keychain: Option<Arc<dyn Keychain>>, clock: Clock) -> Self {
        Self {
            api_base,
            http: reqwest::Client::new(),
            keychain,
            clock,
            random: Arc::new(rand::random::<f64>),
            state: Mutex::new(State::default()),
            next_profile_id: AtomicU64::new(0),
        }
    }

    /// Replaces the jitter source; tests pin it.
    pub fn with_random(mut self, random: Random) -> Self {
        self.random = random;
        self
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn keychain_record(&self, service: &str, account: &str) -> Option<Credentials> {
        let value = self.keychain.as_ref()?.read(service, account).await?;
        store::credential_record(&value)
    }

    /// Re-read the selected login; Claude Code owns token refresh.
    async fn resolve_credentials(&self, route: &Route, env: &Env) -> Option<Credentials> {
        match route {
            Route::Claude { path } => store::read_credential_file(path).await,
            Route::Keychain { service, account } => {
                let service = service.as_deref().unwrap_or(keychain::KEYCHAIN_SERVICE);
                let account = account
                    .clone()
                    .unwrap_or_else(|| store::default_keychain_account(env));
                self.keychain_record(service, &account).await
            }
        }
    }

    /// The Keychain item when it holds a login, else the credential file.
    async fn claude_route(&self, home: &str, env: &Env) -> Route {
        let route = store::keychain_route(env);
        if let Route::Keychain {
            service: Some(service),
            account: Some(account),
        } = &route
            && self.keychain_record(service, account).await.is_some()
        {
            return route;
        }
        Route::Claude {
            path: store::credential_path(home, env),
        }
    }

    async fn routes(&self, scope: &UsageScope) -> Vec<Route> {
        // Pi and OMP routes are deferred.
        if matches!(&scope.kind, ScopeKind::Session { provider, .. } if provider != "claude") {
            return Vec::new();
        }
        let launch = scope.launch.as_ref();
        let mut env = scope.env.clone();
        if let Some(launch) = launch {
            env.extend(launch.env.clone());
        }
        if store::suppress_local_auth(&env, launch) {
            return Vec::new();
        }
        let mut home = scope.home.to_string_lossy().into_owned();
        if launch.is_some() || matches!(scope.kind, ScopeKind::Session { .. }) {
            home = store::env_home(&env, &home);
        }
        vec![self.claude_route(&home, &env).await]
    }

    async fn discover_accounts(&self, scope: &UsageScope) -> Vec<UsageAccount> {
        let mut accounts = Vec::new();
        for route in self.routes(scope).await {
            let Some(credentials) = self.resolve_credentials(&route, &scope.env).await else {
                continue;
            };
            let input = UsageInput {
                route,
                account_key: None,
            };
            let route_json = serde_json::to_string(&input.route).unwrap_or_default();
            let fallback = |input: &UsageInput| UsageAccount {
                key: sha256_hex(&route_json),
                label: None,
                harness: Some("Claude".into()),
                provider: Some("claude".into()),
                input: serde_json::to_value(input).unwrap_or(Value::Null),
            };
            if credentials
                .expires
                .is_some_and(|expires| expires <= self.now() as f64)
            {
                accounts.push(fallback(&input));
                continue;
            }
            let login = login_key(&input.route);
            let offline = matches!(scope.kind, ScopeKind::Session { offline: true, .. });
            let token = &credentials.access_token;
            let profile = if let Some(key) = credentials.local_account_key() {
                let label = |identity: &Identity| match identity {
                    Identity::Account { key: cached, label } if cached == &key => label.clone(),
                    _ => None,
                };
                let label = self
                    .cached_profile(token)
                    .await
                    .as_ref()
                    .and_then(label)
                    .or_else(|| self.state().known.get(&login).and_then(label));
                Some(Identity::Account { key, label })
            } else if offline {
                self.cached_profile(token).await
            } else {
                match self.read_profile(token, &login).await {
                    Ok(profile) => Some(profile),
                    Err(_) => self.state().known.get(&login).cloned(),
                }
            };
            match profile {
                Some(Identity::Account { key, label }) => {
                    let input = UsageInput {
                        account_key: Some(key.clone()),
                        ..input
                    };
                    accounts.push(UsageAccount {
                        key,
                        label,
                        harness: Some("Claude".into()),
                        provider: Some("claude".into()),
                        input: serde_json::to_value(&input).unwrap_or(Value::Null),
                    });
                }
                // Keep the login visible; fetching usage reports the vendor failure.
                _ if offline => continue,
                _ => accounts.push(fallback(&input)),
            }
        }
        accounts
    }

    async fn fetch_usage(&self, scope: &UsageScope, input: &Value) -> Result<UsageReport, String> {
        let input = UsageInput::parse(input)?;
        let credentials = self
            .resolve_credentials(&input.route, &scope.env)
            .await
            .ok_or("Claude login store no longer exists")?;
        let refreshed_by = Some("claude".to_string());
        if let Some(expires) = credentials.expires
            && expires <= self.now() as f64
        {
            let expires_at = iso_from_ms(expires).ok_or("Invalid time value")?;
            return Ok(UsageReport::Unavailable {
                problem: UsageProblem::Expired {
                    expires_at,
                    refreshed_by,
                },
            });
        }
        let login = login_key(&input.route);
        let call = async {
            if let Some(status) = self
                .verify_login_account(&credentials, &login, input.account_key.as_deref())
                .await?
            {
                return Ok(UsageCall::Rejected(status));
            }
            self.call_usage_api(&credentials.access_token, &login).await
        };
        let body = match call.await {
            Ok(UsageCall::Ok(body)) => body,
            Ok(UsageCall::Rejected(status)) => return Ok(rejected(status, refreshed_by)),
            Err(CallError::RateLimited(until)) => {
                return Ok(UsageReport::Error {
                    error: "Rate limited by Claude.".into(),
                    retry_at: iso_from_ms(until),
                });
            }
            Err(CallError::Failed(message)) => return Err(message),
        };
        let plan = report::plan_label(
            credentials.subscription_type.as_deref(),
            credentials.rate_limit_tier.as_deref(),
        );
        let resp = report::parse_response(&body)
            .map_err(|m| format!("Unexpected Claude usage response: {}", m.0))?;
        Ok(UsageReport::Available(report::available_report(
            &resp, plan,
        )))
    }

    async fn get(&self, path: &str, token: &str) -> Result<reqwest::Response, String> {
        self.http
            .get(format!("{}{path}", self.api_base))
            .timeout(HTTP_TIMEOUT)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .header("anthropic-beta", OAUTH_BETA)
            .send()
            .await
            .map_err(|err| err.to_string())
    }

    /// `Err(RateLimited)` while the login waits after a 429.
    fn assert_not_rate_limited(&self, login: &str) -> Result<(), CallError> {
        let now = self.now() as f64;
        match self.state().waits.get(login) {
            Some(wait) if wait.until > now => Err(CallError::RateLimited(wait.until)),
            _ => Ok(()),
        }
    }

    /// Records a 429 for the login and returns when it may call again.
    fn record_rate_limit_locked(
        &self,
        state: &mut State,
        login: &str,
        retry_after: Option<&str>,
    ) -> CallError {
        let now = self.now() as f64;
        let strikes = state
            .waits
            .get(login)
            .map_or(0, |wait| wait.strikes)
            .saturating_add(1)
            .min(WAIT_FLOOR_MS.len());
        let floor = WAIT_FLOOR_MS[strikes - 1];
        let base = MAX_WAIT_MS.min(floor.max(retry_after_ms(retry_after, now).unwrap_or(0.0)));
        let sample = (self.random)().clamp(0.0, 1.0);
        let jitter = ((base * JITTER_RATIO).min(MAX_JITTER_MS) * sample).round();
        let until = now + MAX_WAIT_MS.min(base + jitter);
        state
            .waits
            .insert(login.to_string(), LoginWait { until, strikes });
        tracing::warn!(
            retry_after = ?retry_after,
            strikes,
            until = %iso_from_ms(until).unwrap_or_default(),
            "Claude OAuth API answered 429"
        );
        CallError::RateLimited(until)
    }

    /// Ends the login's wait and takes one strike off.
    fn decay_rate_limit(&self, login: &str) {
        let mut state = self.state();
        let Some(wait) = state.waits.get_mut(login) else {
            return;
        };
        wait.strikes -= 1;
        wait.until = 0.0;
        if wait.strikes == 0 {
            state.waits.remove(login);
        }
    }

    async fn call_usage_api(&self, token: &str, login: &str) -> Result<UsageCall, CallError> {
        self.assert_not_rate_limited(login)?;
        let res = self.get("/api/oauth/usage", token).await?;
        let status = res.status().as_u16();
        if status == 429 {
            let header = res
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok());
            return Err(self.record_rate_limit_locked(&mut self.state(), login, header));
        }
        if status == 401 || status == 403 {
            return Ok(UsageCall::Rejected(status));
        }
        if !res.status().is_success() {
            return Err(format!("Claude usage API returned {status}").into());
        }
        self.decay_rate_limit(login);
        res.json::<Value>()
            .await
            .map(UsageCall::Ok)
            .map_err(|err| err.to_string().into())
    }

    fn prune_profiles(&self, now: i64) {
        self.state()
            .profiles
            .retain(|(_, entry)| now - entry.at < PROFILE_TTL_MS);
    }

    /// A profile already read (or being read) for this token; never calls the API, and a failed
    /// read counts as none.
    async fn cached_profile(&self, token: &str) -> Option<Identity> {
        self.prune_profiles(self.now());
        let hash = sha256_hex(token);
        let cached = self
            .state()
            .profiles
            .iter()
            .find(|(key, _)| *key == hash)
            .map(|(_, entry)| entry.result.clone())?;
        cached.await.ok()
    }

    /// The usage endpoint meters the organization the token selects, so a fetch for an account
    /// first checks the token still belongs to it. A login that names its account is checked
    /// against that first. Without an account key only a cached answer is consulted.
    async fn verify_login_account(
        &self,
        credentials: &Credentials,
        login: &str,
        account_key: Option<&str>,
    ) -> Result<Option<u16>, CallError> {
        const SWITCHED: &str =
            "This Claude login now belongs to a different account. Refresh the usage list.";
        if let (Some(local), Some(expected)) = (credentials.local_account_key(), account_key)
            && local != expected
        {
            return Err(CallError::Failed(SWITCHED.into()));
        }
        let token = &credentials.access_token;
        let profile = match account_key {
            Some(_) => Some(self.read_profile(token, login).await?),
            None => self.cached_profile(token).await,
        };
        if let Some(Identity::Rejected(status)) = profile {
            return Ok(Some(status));
        }
        if let Some(expected) = account_key {
            let actual = match &profile {
                Some(Identity::Account { key, .. }) => Some(key.as_str()),
                _ => None,
            };
            if actual != Some(expected) {
                return Err(CallError::Failed(SWITCHED.into()));
            }
        }
        Ok(None)
    }

    async fn read_profile(&self, token: &str, login: &str) -> Result<Identity, CallError> {
        let token_hash = sha256_hex(token);
        let now = self.now();
        self.prune_profiles(now);
        let id = self.next_profile_id.fetch_add(1, Ordering::Relaxed);
        let result = {
            let mut state = self.state();
            let existing = state
                .profiles
                .iter()
                .find(|(key, _)| *key == token_hash)
                .map(|(_, entry)| (entry.id, entry.result.clone()));
            if let Some(result) = existing {
                result
            } else {
                if let Some(wait) = state.waits.get(login)
                    && wait.until > now as f64
                {
                    return Err(CallError::RateLimited(wait.until));
                }
                while state.profiles.len() >= PROFILE_CACHE_LIMIT {
                    state.profiles.remove(0);
                }
                let request = profile_request(
                    self.http.clone(),
                    format!("{}/api/oauth/profile", self.api_base),
                    token.to_string(),
                )
                .boxed()
                .shared();
                state.profiles.push((
                    token_hash.clone(),
                    CachedProfile {
                        at: now,
                        id,
                        result: request.clone(),
                    },
                ));
                (id, request)
            }
        };
        let (id, request) = result;
        let outcome = request.await;
        let mut state = self.state();
        if let Ok(profile @ Identity::Account { .. }) = &outcome {
            state.known.insert(login.to_owned(), profile.clone());
        }
        if outcome.is_err() {
            let first = state.profiles.iter().any(|(_, entry)| entry.id == id);
            state.profiles.retain(|(_, entry)| entry.id != id);
            if let Err(ProfileError::TooManyRequests(header)) = &outcome {
                if first {
                    return Err(self.record_rate_limit_locked(
                        &mut state,
                        login,
                        header.as_deref(),
                    ));
                }
                if let Some(wait) = state.waits.get(login) {
                    return Err(CallError::RateLimited(wait.until));
                }
            }
        }
        outcome.map_err(|error| match error {
            ProfileError::TooManyRequests(_) => {
                CallError::Failed("Claude profile API returned 429".into())
            }
            ProfileError::Failed(message) => CallError::Failed(message),
        })
    }
}

/// The login's locator, hashed: the key its 429 wait belongs to.
fn login_key(route: &Route) -> String {
    sha256_hex(&serde_json::to_string(route).unwrap_or_default())
}

async fn profile_request(
    http: reqwest::Client,
    url: String,
    token: String,
) -> Result<Identity, ProfileError> {
    let response = http
        .get(url)
        .timeout(HTTP_TIMEOUT)
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .header("anthropic-beta", OAUTH_BETA)
        .send()
        .await
        .map_err(|err| ProfileError::Failed(err.to_string()))?;
    let status = response.status().as_u16();
    if status == 429 {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        return Err(ProfileError::TooManyRequests(retry_after));
    }
    if status == 401 || status == 403 {
        return Ok(Identity::Rejected(status));
    }
    if !response.status().is_success() {
        return Err(ProfileError::Failed(format!(
            "Claude profile API returned {status}"
        )));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|err| ProfileError::Failed(err.to_string()))?;
    parse_profile(&body)
        .ok_or_else(|| ProfileError::Failed("Unexpected Claude profile response".into()))
}

fn parse_profile(body: &Value) -> Option<Identity> {
    let account = body.get("account")?.as_object()?;
    let organization = body.get("organization")?.as_object()?;
    let uuid = account.get("uuid")?.as_str().filter(|u| !u.is_empty())?;
    let org = organization
        .get("uuid")?
        .as_str()
        .filter(|u| !u.is_empty())?;
    let email = json::opt_str(account, "email").ok()?;
    Some(Identity::Account {
        key: format!("{uuid}.{org}"),
        label: email.filter(|e| !e.is_empty()),
    })
}

fn rejected(status: u16, refreshed_by: Option<String>) -> UsageReport {
    UsageReport::Unavailable {
        problem: UsageProblem::Rejected {
            status,
            refreshed_by,
        },
    }
}

/// `Retry-After` as delta seconds or an HTTP date, in ms from `now`.
fn retry_after_ms(header: Option<&str>, now: f64) -> Option<f64> {
    let header = header.filter(|h| !h.is_empty())?;
    let seconds = json::js_string_to_number(header);
    if seconds.is_finite() {
        return Some((seconds * 1000.0).max(0.0));
    }
    let at = httpdate::parse_http_date(header.trim()).ok()?;
    let at = at.duration_since(UNIX_EPOCH).ok()?.as_millis() as f64;
    Some((at - now).max(0.0))
}

/// JS `new Date(ms).toISOString()`; `None` where JS throws `RangeError`.
fn iso_from_ms(ms: f64) -> Option<String> {
    if !ms.is_finite() || ms.abs() > 8.64e15 {
        return None;
    }
    let ms = ms.trunc() as i64;
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let year = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else if year < 0 {
        format!("-{:06}", -year)
    } else {
        format!("+{year:06}")
    };
    Some(format!(
        "{year}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1000 % 60,
        rem % 1000
    ))
}

#[async_trait]
impl UsageSource for ClaudeUsage {
    fn meta(&self) -> UsageSourceMeta {
        UsageSourceMeta {
            id: "claude".into(),
            label: "Claude".into(),
            icon: Some(ICON.into()),
            provider: Some("claude".into()),
            providers: vec!["claude".into()],
            locator_env_keys: [
                "CLAUDE_CONFIG_DIR",
                "CLAUDE_SECURESTORAGE_CONFIG_DIR",
                "PI_CODING_AGENT_DIR",
            ]
            .map(Into::into)
            .into(),
            refresh: Default::default(),
            cache_ttl_ms: Some(CACHE_TTL_MS),
        }
    }

    async fn discover(&self, scope: &UsageScope) -> anyhow::Result<Vec<UsageAccount>> {
        Ok(self.discover_accounts(scope).await)
    }

    async fn fetch(&self, scope: &UsageScope, input: &Value) -> UsageReport {
        match self.fetch_usage(scope, input).await {
            Ok(report) => report,
            Err(error) => {
                tracing::warn!(source_id = %self.meta().id, %error, "Usage fetch failed");
                UsageReport::Error {
                    error,
                    retry_at: None,
                }
            }
        }
    }
}
