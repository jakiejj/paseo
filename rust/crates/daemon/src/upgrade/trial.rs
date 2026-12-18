//! The candidate's trial: for `trial_secs` it serves for real while it
//! checks that it works, then reports a verdict to the standby.
//!
//! It fails, as soon as one is seen, on:
//! - a health check: `daemon.status` over the local socket, `GET /health`
//!   and `daemon.status` over the WebSocket with a short-lived token;
//! - an `agent.error` event (a turn that ended in an error, a session that
//!   would not resume), except one whose provider cannot run turns now
//!   (`provider_unavailable`: no quota, signed out, rate limited) and the
//!   canary's own, which the canary judges;
//! - an ERROR event or a panic in this process ([`crate::logfile::ERRORS`]);
//! - the canary: a fresh agent (the first of `[upgrade] canary_providers`,
//!   Haiku for Claude) is told to run a shell command and reply with its
//!   output, and must reply with exactly what the command prints. A provider
//!   that cannot run turns now hands the canary to the next one. When none
//!   can, the trial fails as inconclusive: the standby serves again, and the
//!   build is not skipped;
//! - at the end, a cluster host reachable before the handover that is not
//!   reachable now. Peers already unreachable before handover are logged and
//!   recorded as skipped, and do not affect the verdict.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use paseo_core::client::Client;
use paseo_core::{Caller, Ctx};
use serde_json::{Value, json};

use paseo_agents::PROVIDER_UNAVAILABLE;

use super::UpgradeConfig;
use super::handover::{Link, Msg};

/// Why a trial failed.
struct Failed {
    reason: String,
    /// The canary found no provider that could run a turn: not the build's
    /// fault ([`super::UpgradeRecord::inconclusive`]).
    inconclusive: bool,
}

impl From<String> for Failed {
    fn from(reason: String) -> Self {
        Self {
            reason,
            inconclusive: false,
        }
    }
}

/// How one canary provider did.
enum Canary {
    /// The provider cannot run turns now (`auth`, `usage_limit`,
    /// `rate_limit`); the next one may.
    Unavailable(String),
    /// Anything else: the build's fault.
    Failed(String),
}

/// Run the trial and act on its verdict. A pass keeps this daemon serving;
/// a fail drains it and ends the run, so the standby serves again.
pub async fn run(ctx: Ctx, link: Arc<Link>) {
    let cfg = super::UpgradeConfig::load(&ctx).unwrap_or_default();
    let verdict = tokio::select! {
        v = judge(&ctx, &link, &cfg) => v,
        _ = ctx.cancel.cancelled() => return,
        _ = link.recv() => {
            finish_without_standby(&ctx.config.home, &link.attempt);
            super::notify_verdict(&ctx, &link.attempt);
            return;
        }
    };
    match verdict {
        Ok(()) => {
            tracing::info!(attempt = %link.attempt, "upgrade trial passed");
            if let Err(e) = link.send(&Msg::Pass).await {
                tracing::warn!("upgrade: could not send the trial verdict: {e}");
            }
            match link.recv().await {
                Some(Msg::Installed) => tracing::info!("upgrade: installed"),
                Some(Msg::InstallFailed { reason }) => hand_back(&ctx, &link, reason.into()).await,
                _ => finish_without_standby(&ctx.config.home, &link.attempt),
            }
            super::notify_verdict(&ctx, &link.attempt);
        }
        Err(reason) => hand_back(&ctx, &link, reason).await,
    }
}

/// The control connection closed while this daemon owns the home. The
/// standby can no longer finalize this trial. Keep serving without claiming
/// that the candidate was installed.
fn finish_without_standby(home: &std::path::Path, attempt: &str) {
    if let Some(record) = super::history(home).pop()
        && record.attempt == attempt
        && !record.outcome.finished()
    {
        super::append(
            home,
            &record.with(
                super::UpgradeOutcome::Aborted,
                Some("the standby disconnected before recording the outcome".into()),
            ),
        );
    }
}

async fn hand_back(ctx: &Ctx, link: &Link, failed: Failed) {
    let Failed {
        reason,
        inconclusive,
    } = failed;
    tracing::warn!(attempt = %link.attempt, inconclusive, "upgrade trial failed: {reason}; handing back");
    super::drain(ctx, Duration::from_secs(link.drain_secs)).await;
    let _ = link
        .send(&Msg::Fail {
            reason,
            inconclusive,
        })
        .await;
    ctx.cancel.cancel();
}

async fn judge(ctx: &Ctx, link: &Link, cfg: &UpgradeConfig) -> Result<(), Failed> {
    // Through the agent interface: the in-process runtime's errors or the
    // agent session holder's.
    let (error_tx, mut errors) = tokio::sync::mpsc::unbounded_channel();
    let following = paseo_core::agent_api::follow(
        ctx,
        paseo_core::agent_api::Listener::live("upgrade-trial", &["agent.error"]),
        move |ev| {
            let _ = error_tx.send(ev.data);
            async {}
        },
    );
    let end = tokio::time::Instant::now() + Duration::from_secs(link.trial_secs);
    let probe = Probe::new(ctx).await?;
    // The canary's workspace: its agents' errors are the canary's to judge.
    let canary_ws = Arc::new(std::sync::OnceLock::<String>::new());
    let canary = {
        let (ctx, cfg, ws) = (ctx.clone(), cfg.clone(), canary_ws.clone());
        tokio::spawn(async move {
            if cfg.canary {
                canary(&ctx, &cfg, &ws).await
            } else {
                Ok(())
            }
        })
    };
    let mut canary = Some(canary);
    let mut tick = tokio::time::interval(Duration::from_secs(cfg.health_every_secs.max(1)));
    let res = loop {
        tokio::select! {
            _ = tokio::time::sleep_until(end) => break Ok(()),
            _ = tick.tick() => {
                if let Err(e) = probe.check().await {
                    break Err(e.into());
                }
                if let Err(e) = holder_live(ctx).await {
                    break Err(e.into());
                }
                let errors = crate::logfile::ERRORS.load(Ordering::Relaxed);
                if errors > 0 {
                    break Err(format!("{errors} error(s) or panic(s) in the daemon log").into());
                }
            }
            Some(data) = errors.recv() => {
                let canary_agent = canary_ws
                    .get()
                    .is_some_and(|ws| data["workspace_id"] == ws.as_str());
                if let Some(kind) = data[PROVIDER_UNAVAILABLE].as_str() {
                    tracing::warn!(
                        agent = %data["agent_id"],
                        kind,
                        "upgrade trial: an agent's provider cannot run turns now; not the build's fault"
                    );
                } else if !canary_agent {
                    break Err(format!("agent error: {data}").into());
                }
            }
            r = async {
                match canary.as_mut() {
                    Some(c) => c.await,
                    None => std::future::pending().await,
                }
            }, if canary.is_some() => {
                canary = None;
                match r {
                    Ok(Ok(())) => tracing::info!("upgrade canary answered correctly"),
                    Ok(Err(e)) => break Err(e),
                    Err(e) => break Err(format!("canary: {e}").into()),
                }
            }
        }
    };
    following.stop();
    probe.close().await;
    res?;
    holder_live(ctx).await?;
    if let Some(c) = canary {
        match c.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(e) => return Err(format!("canary: {e}").into()),
        }
    }
    for peer in &link.skipped_peers {
        tracing::info!(
            attempt = %link.attempt,
            peer = %peer.id,
            reason = %peer.reason,
            "upgrade trial skipped cluster peer"
        );
    }
    let now = super::reachable_peers(ctx).await;
    let missing = missing_peers(&link.peers, &now);
    if !missing.is_empty() {
        return Err(format!("cluster hosts not reachable again: {missing:?}").into());
    }
    Ok(())
}

/// A holder-attached candidate passes only while its holder answers the
/// passive probe (no controller lease); a dead or hung holder fails the
/// trial instead of being installed over.
#[cfg(unix)]
async fn holder_live(ctx: &Ctx) -> Result<(), String> {
    if !crate::holder_attached(ctx) {
        return Ok(());
    }
    crate::holder_probe(&ctx.config.home)
        .await
        .map(drop)
        .map_err(|e| format!("agent holder: {e:#}"))
}

#[cfg(not(unix))]
async fn holder_live(_: &Ctx) -> Result<(), String> {
    Ok(())
}

fn missing_peers(reachable_before: &[String], reachable_after: &[String]) -> Vec<String> {
    reachable_before
        .iter()
        .filter(|peer| !reachable_after.contains(peer))
        .cloned()
        .collect()
}

/// The ways clients reach this daemon.
struct Probe {
    ctx: Ctx,
    token_id: Option<String>,
    secret: Option<String>,
}

impl Probe {
    async fn new(ctx: &Ctx) -> Result<Self, String> {
        let (token_id, secret) = match ctx
            .auth
            .issue_client_expiring("upgrade-trial", Duration::from_secs(3600))
            .await
        {
            Ok((info, secret)) => (Some(info.id), Some(secret)),
            Err(e) => return Err(format!("issue a trial token: {e:#}")),
        };
        Ok(Self {
            ctx: ctx.clone(),
            token_id,
            secret,
        })
    }

    async fn check(&self) -> Result<(), String> {
        #[cfg(unix)]
        {
            let sock = self.ctx.config.home.join(paseo_core::server::SOCKET_FILE);
            if sock.exists() {
                let c = Client::connect_unix(&sock)
                    .await
                    .map_err(|e| format!("local socket: {e:#}"))?;
                let r = call(&c, "daemon.status").await;
                c.shutdown().await;
                r.map_err(|e| format!("local socket: {e}"))?;
            }
        }
        if let Some(url) = self.ctx.loopback_url("/health") {
            let ok = reqwest::Client::new()
                .get(&url)
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .and_then(|r| r.error_for_status());
            ok.map_err(|e| format!("{url}: {e}"))?;
            if let (Some(ws), Some(secret)) = (self.ctx.loopback_url("/ws"), &self.secret) {
                let ws = ws.replacen("http://", "ws://", 1);
                let c = tokio::time::timeout(Duration::from_secs(10), Client::connect(&ws, secret))
                    .await
                    .map_err(|_| format!("{ws}: connect timed out"))?
                    .map_err(|e| format!("{ws}: {e:#}"))?;
                let r = call(&c, "daemon.status").await;
                c.shutdown().await;
                r.map_err(|e| format!("{ws}: {e}"))?;
            }
        }
        Ok(())
    }

    async fn close(&self) {
        if let Some(id) = &self.token_id {
            let _ = self.ctx.auth.delete_expiring(id).await;
        }
    }
}

async fn call(c: &Client, method: &str) -> Result<Value, String> {
    tokio::time::timeout(Duration::from_secs(20), c.call(method, json!({}), None))
        .await
        .map_err(|_| format!("{method}: no answer in 20s"))?
        .map_err(|e| format!("{method}: {e}"))
}

async fn local(ctx: &Ctx, method: &str, params: Value) -> Result<Value, String> {
    ctx.call_local(Caller::Internal, method, params, None, None)
        .await
        .map_err(|e| format!("{method}: {}", e.message))
}

/// What the canary's command prints, and the command.
fn canary_task(seed: u64) -> (String, String) {
    let (a, b) = (11 + seed % 89, 13 + (seed / 89) % 97);
    (
        format!("paseo-canary-{}", a * b),
        format!("printf 'paseo-canary-%s\\n' $(({a}*{b}))"),
    )
}

pub fn canary_prompt(cmd: &str) -> String {
    format!(
        "Daemon upgrade check. Run this shell command and reply with only its output, \
         nothing else:\n\n```sh\n{cmd}\n```"
    )
}

/// Run the canary with each of `[upgrade] canary_providers` in turn until
/// one answers; the next one runs only when a provider cannot run turns
/// now. Sets `ws` to the canary's workspace.
async fn canary(
    ctx: &Ctx,
    cfg: &UpgradeConfig,
    ws: &std::sync::OnceLock<String>,
) -> Result<(), Failed> {
    let dir = super::dir(&ctx.config.home).join("canary");
    std::fs::create_dir_all(&dir).map_err(|e| format!("canary: {}: {e}", dir.display()))?;
    let opened = local(ctx, "project.open", json!({ "path": dir }))
        .await
        .map_err(|e| format!("canary: {e}"))?;
    let id = opened["workspace"]["id"]
        .as_str()
        .ok_or_else(|| "canary: project.open returned no workspace".to_string())?
        .to_string();
    let _ = ws.set(id.clone());
    let seed = u64::try_from(super::now_ms()).unwrap_or(0) ^ u64::from(std::process::id());
    let mut unavailable = Vec::new();
    let mut verdict = None;
    for (i, (provider, model)) in cfg.canaries().into_iter().enumerate() {
        let seed = seed.wrapping_add(i as u64);
        match canary_with(ctx, cfg, &id, &provider, model, seed).await {
            Ok(()) => {
                if !unavailable.is_empty() {
                    tracing::info!(provider, "upgrade canary answered after a fallback");
                }
                verdict = Some(Ok(()));
                break;
            }
            Err(Canary::Unavailable(why)) => {
                tracing::warn!(provider, "upgrade canary: {why}; trying the next provider");
                unavailable.push(format!("{provider}: {why}"));
            }
            Err(Canary::Failed(why)) => {
                verdict = Some(Err(Failed::from(format!("canary ({provider}): {why}"))));
                break;
            }
        }
    }
    // Out of the app's project list again.
    if let Some(pid) = opened["project"]["id"].as_str() {
        let _ = local(ctx, "project.remove", json!({ "id": pid })).await;
    }
    verdict.unwrap_or_else(|| {
        Err(Failed {
            reason: format!(
                "canary inconclusive: no canary provider could run a turn ({})",
                unavailable.join("; ")
            ),
            inconclusive: true,
        })
    })
}

/// One canary agent of `provider` in the canary's workspace `ws`.
async fn canary_with(
    ctx: &Ctx,
    cfg: &UpgradeConfig,
    ws: &str,
    provider: &str,
    model: Option<String>,
    seed: u64,
) -> Result<(), Canary> {
    let (expect, cmd) = canary_task(seed);
    let mut p = json!({
        "workspace_id": ws,
        "provider": provider,
        "title": "Upgrade canary",
        "prompt": canary_prompt(&cmd),
    });
    if let Some(m) = model {
        p["model"] = json!(m);
    }
    let created = local(ctx, "agent.create", p)
        .await
        .map_err(Canary::Failed)?;
    let id = created["id"]
        .as_str()
        .or_else(|| created["agent"]["id"].as_str())
        .ok_or_else(|| Canary::Failed("agent.create returned no id".into()))?
        .to_string();
    let res = answer(ctx, &id, Duration::from_secs(cfg.canary_timeout_secs)).await;
    let _ = local(ctx, "agent.archive", json!({ "id": id })).await;
    let _ = local(ctx, "agent.delete", json!({ "id": id })).await;
    let text = res?;
    if text.trim() == expect {
        Ok(())
    } else {
        Err(Canary::Failed(format!(
            "expected {expect:?}, the agent replied {:?}",
            truncate(&text)
        )))
    }
}

/// Wait for the canary's turn to end, allowing whatever it asks permission
/// for, and return its last reply.
async fn answer(ctx: &Ctx, id: &str, limit: Duration) -> Result<String, Canary> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(Canary::Failed(format!(
                "no answer within {}s",
                limit.as_secs()
            )));
        }
        let pending = local(ctx, "agent.permissions", json!({ "id": id }))
            .await
            .map_err(Canary::Failed)?;
        for req in pending.as_array().into_iter().flatten() {
            let options = req["options"].as_array().cloned().unwrap_or_default();
            let allow = options
                .iter()
                .find(|o| o["kind"] == json!("allow_once"))
                .or_else(|| {
                    options
                        .iter()
                        .find(|o| o["kind"].as_str().is_some_and(|k| k.starts_with("allow")))
                });
            if let (Some(o), Some(rid)) = (allow, req["request_id"].as_str()) {
                let _ = local(
                    ctx,
                    "agent.permission.respond",
                    json!({ "id": id, "request_id": rid, "option_id": o["id"] }),
                )
                .await;
            }
        }
        let a = local(ctx, "agent.wait", json!({ "id": id, "timeout_ms": 1000 }))
            .await
            .map_err(Canary::Failed)?;
        let status = a["status"].as_str().unwrap_or_default();
        if matches!(status, "idle" | "error") {
            let items = local(ctx, "agent.timeline.get", json!({ "id": id, "limit": 100 }))
                .await
                .map_err(Canary::Failed)?;
            let items: Vec<&Value> = items.as_array().into_iter().flatten().collect();
            if status == "error" {
                return Err(errored(&items));
            }
            return items
                .iter()
                .rev()
                .find(|i| i["kind"] == json!("assistant_message"))
                .and_then(|i| i["data"]["text"].as_str().map(String::from))
                .ok_or_else(|| Canary::Failed("the canary agent did not reply".into()));
        }
    }
}

/// The canary agent's turn ended in an error: its last `error` item says
/// whether its provider cannot run turns now (`provider_unavailable`).
fn errored(items: &[&Value]) -> Canary {
    let error = items.iter().rev().find(|i| i["kind"] == json!("error"));
    let message = error
        .and_then(|i| i["data"]["message"].as_str())
        .map(truncate)
        .unwrap_or_default();
    match error.and_then(|i| i["data"][PROVIDER_UNAVAILABLE].as_str()) {
        Some(kind) => Canary::Unavailable(format!("{kind} ({message})")),
        None => Canary::Failed(format!("the canary agent errored: {message}")),
    }
}

fn truncate(s: &str) -> String {
    s.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_provider_that_cannot_run_turns_is_unavailable_not_failed() {
        let limited = json!({"kind": "error", "data": {"message": "You've hit your usage limit.", "code": "internal", "provider_unavailable": "usage_limit"}});
        let broken = json!({"kind": "error", "data": {"message": "boom", "code": "internal"}});
        let reply = json!({"kind": "assistant_message", "data": {"text": "hi"}});
        assert!(
            matches!(errored(&[&reply, &limited]), Canary::Unavailable(w) if w.starts_with("usage_limit"))
        );
        assert!(matches!(errored(&[&limited, &broken]), Canary::Failed(w) if w.contains("boom")));
        assert!(matches!(errored(&[&reply]), Canary::Failed(_)));
    }

    #[test]
    fn a_peer_unreachable_before_and_after_does_not_fail_the_trial() {
        let (reachable_before, skipped) = super::super::split_peer_statuses(
            [
                ("hst_reachable".into(), true),
                ("hst_sleeping".into(), false),
            ],
            "hst_local",
        );
        let reachable_after = vec!["hst_reachable".to_string()];
        assert!(missing_peers(&reachable_before, &reachable_after).is_empty());
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].id, "hst_sleeping");
        assert_eq!(skipped[0].reason, "not_reachable_before_switch");
    }

    #[test]
    fn a_peer_reachable_before_but_missing_after_fails_the_trial() {
        let reachable_before = vec!["hst_online".to_string()];
        let reachable_after = Vec::new();
        assert_eq!(
            missing_peers(&reachable_before, &reachable_after),
            vec!["hst_online"]
        );
    }

    #[test]
    fn the_canary_needs_the_command_run() {
        let (expect, cmd) = canary_task(12345);
        let out = std::process::Command::new("sh")
            .args(["-c", &cmd])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        assert_eq!(out, expect);
        // The answer is not in the prompt.
        assert!(!canary_prompt(&cmd).contains(&expect));
    }
}
