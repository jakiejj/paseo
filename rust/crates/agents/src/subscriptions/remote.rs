//! A mirror is an outgoing subscription whose target is host-qualified.
//! Poll the target host in batches. Never synthesize a finished event from
//! an idle snapshot. Its own durable listener handles even very short turns.
use super::*;
use crate::runtime::Route;
use futures::StreamExt;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub(super) struct Observation {
    subscription: String,
    pub active: bool,
    pub title: String,
    pub status: AgentStatus,
    pub waiting_on: usize,
    bound: bool,
}

#[derive(Deserialize, JsonSchema)]
struct Track {
    subscriber: String,
    target: String,
    bound: bool,
    remove: bool,
}

#[derive(Deserialize, JsonSchema)]
struct Observe {
    /// (subscriber id on the authenticated host, target id here)
    edges: Vec<(String, String)>,
    /// An archived subscriber retires exactly the delivery record it observed.
    #[serde(default)]
    retired: BTreeMap<String, String>,
}

async fn observe(
    agents: &Agents,
    ctx: &Ctx,
    host: &str,
    p: Observe,
) -> ApiResult<Vec<Option<Observation>>> {
    let watches = agent_api::change_request_counts(ctx)
        .await
        .map_err(internal)?;
    let mut snapshots = Vec::with_capacity(p.edges.len());
    for (id, target) in p.edges {
        let subscriber = agent_ref(host, &id);
        let Some(row) = by_target(ctx, &target)
            .await?
            .into_iter()
            .find(|r| r.subscriber == subscriber)
        else {
            snapshots.push(None);
            continue;
        };
        if p.retired.get(&row.id) == Some(&subscriber) {
            remove(ctx, &row.id).await;
            snapshots.push(None);
            continue;
        }
        let agent = match agents.get(&target).await {
            Ok(a) if !a.archived => a,
            Ok(_) => {
                snapshots.push(None);
                continue;
            }
            Err(e) if e.code == "not_found" => {
                snapshots.push(None);
                continue;
            }
            Err(e) => return Err(e),
        };
        let waiting_on = waiting_on(agents, ctx, &agent, true, &watches).await?;
        snapshots.push(Some(Observation {
            subscription: row.id,
            active: row.delivering
                || waiting_on > 0
                || root_work(agents, &target, &BTreeSet::from([subscriber]), &watches).await,
            title: title_of(&agent),
            status: agent.status,
            waiting_on,
            bound: row.bound_to_parent,
        }));
    }
    Ok(snapshots)
}

async fn lost_host(agents: &Agents, ctx: &Ctx, host: &str, r: &Row) {
    let Some((_, id)) = r.target.split_once('/') else {
        return;
    };
    let title = r.observation.as_ref().map_or(id, |o| &o.title);
    let text = format!(
        "Host {host} was removed.\n\nStatus of agent {id} ({title}) is unknown.\n\nServer: {host}\n\nYour subscription to this agent has been removed."
    );
    outbox::enqueue(
        agents,
        ctx,
        None,
        &r.subscriber,
        outbox::Message {
            host: host.to_owned(),
            text,
            op: format!("subscription:{}:removed", r.id),
            from: NoticeFrom {
                agent_id: id.to_owned(),
                title: title.to_owned(),
                event: "errored".into(),
            },
        },
    )
    .await;
    remove(ctx, &r.id).await;
}

/// Keep the peer's delivery id through disconnects, outside the agent's
/// active subscription list. The next observation acknowledges removal.
pub(super) async fn retire(ctx: &Ctx, row: &Row) {
    let id = row.id.clone();
    if let Err(e) = ctx
        .db
        .call(move |c| {
            c.execute(
                "UPDATE agent_subscriptions SET subscriber='retired:' || id || ':' || subscriber
                   WHERE id=?1",
                [id],
            )?;
            Ok(())
        })
        .await
    {
        tracing::warn!("retiring remote subscription: {e}");
    }
}

fn retired_owner(row: &Row) -> Option<&str> {
    row.subscriber
        .strip_prefix("retired:")?
        .split_once(':')
        .map(|(_, owner)| owner)
}

pub(super) async fn retired(
    ctx: &Ctx,
    subscriber: &str,
    target: &str,
    op: &str,
) -> ApiResult<bool> {
    Ok(by_target(ctx, target).await?.into_iter().any(|r| {
        retired_owner(&r) == Some(subscriber)
            && r.observation
                .as_ref()
                .is_some_and(|o| op.starts_with(&format!("subscription:{}:", o.subscription)))
    }))
}

async fn refresh(agents: &Agents, ctx: &Ctx, host: &str, rows: &[Row]) -> ApiResult<bool> {
    let mut edges = Vec::new();
    let mut retired = BTreeMap::new();
    for row in rows {
        if let Some(owner) = retired_owner(row)
            && let Some(observation) = &row.observation
        {
            retired.insert(observation.subscription.clone(), owner);
        }
        let Some((_, subscriber)) = row.subscriber.split_once('/') else {
            return Err(internal("invalid subscriber"));
        };
        let Some((_, target)) = row.target.split_once('/') else {
            return Err(internal("invalid target"));
        };
        edges.push((subscriber, target));
    }
    let route = Route::ObserveSubscriptions {
        host: host.to_owned(),
        params: json!({"edges":edges,"retired":retired}),
    };
    let observations: Vec<Option<Observation>> =
        match tokio::time::timeout(Duration::from_secs(5), route.run(ctx)).await {
            Ok(Ok(value)) => serde_json::from_value(value).map_err(internal)?,
            Ok(Err(e)) if e.code == "host_removed" => {
                for r in rows {
                    if retired_owner(r).is_some() {
                        remove(ctx, &r.id).await;
                    } else {
                        lost_host(agents, ctx, host, r).await;
                    }
                }
                return Ok(true);
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(ApiError::unavailable("subscription observation timed out")),
        };
    if observations.len() != rows.len() {
        return Err(internal("incomplete subscription observation"));
    }
    let mut changed = false;
    for (row, obs) in rows.iter().zip(observations) {
        let Some(snapshot) = obs else {
            remove(ctx, &row.id).await;
            changed = true;
            continue;
        };
        if retired_owner(row).is_some() && row.observation.is_some() {
            // The target now has a different subscription for this pair.
            remove(ctx, &row.id).await;
            continue;
        }
        if row.observation.as_ref() == Some(&snapshot) {
            continue;
        }
        let id = row.id.clone();
        ctx.db
            .call(move |c| {
                c.execute(
                    "UPDATE agent_subscriptions SET observation=?2, bound_to_parent=?3 WHERE id=?1",
                    params![id, serde_json::to_string(&snapshot)?, snapshot.bound],
                )?;
                Ok(())
            })
            .await
            .map_err(internal)?;
        changed = true;
    }
    Ok(changed)
}

async fn track(agents: &Agents, ctx: &Ctx, p: Track) -> ApiResult<bool> {
    let Some((host, id)) = p.target.split_once('/') else {
        return Err(ApiError::bad_request("expected remote agent reference"));
    };
    if host == ctx.host_id
        || host.is_empty()
        || id.is_empty()
        || id.contains('/')
        || !p.subscriber.starts_with(&format!("{}/", ctx.host_id))
    {
        return Err(ApiError::bad_request(
            "expected local subscriber and remote target",
        ));
    }
    if p.remove {
        unsubscribe(ctx, &p.subscriber, &p.target).await?;
        recheck(agents, ctx).await;
        return Ok(true);
    }
    let subscriber = p.subscriber.clone();
    let target = p.target.clone();
    ctx.db
        .call(move |c| {
            // Re-subscribing after restoring the agent supersedes any
            // queued removal for this same pair.
            let tx = c.transaction()?;
            tx.execute(
                "DELETE FROM agent_subscriptions
                        WHERE subscriber='retired:' || id || ':' || ?1 AND target=?2",
                params![subscriber, target],
            )?;
            insert(&tx, &subscriber, &target, p.bound)?;
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(internal)?;
    let rows = by_target(ctx, &p.target).await?;
    // A replay of agent.create after an explicit unsubscribe must not
    // resurrect the edge. Confirm against the target's actual row.
    if let Err(e) = refresh(agents, ctx, host, &rows).await {
        tracing::debug!(%host, "retrying initial subscription observation: {}",e.message);
    }
    Ok(true)
}

pub(super) fn register(reg: &mut Registry, agents: Arc<Agents>) {
    let a = agents.clone();
    reg.method(
        "agent.subscription.track",
        MethodOpts::internal("Index a routed subscription on the subscriber's host"),
        move |req, p: Track| {
            let a = a.clone();
            async move {
                if !matches!(req.caller, Caller::Internal) {
                    return Err(ApiError::forbidden(
                        "only the local daemon tracks subscriptions",
                    ));
                }
                track(&a, &req.ctx, p).await?;
                Ok(paseo_core::Done::ok())
            }
        },
    );
    reg.method(
        "agent.subscription.observe",
        MethodOpts::internal("Read local work for a peer's agent subscriptions"),
        move |req, p: Observe| {
            let a = agents.clone();
            async move {
                let Caller::Peer { host } = &req.caller else {
                    return Err(ApiError::forbidden("expected a peer"));
                };
                observe(&a, &req.ctx, host, p).await
            }
        },
    );
}

pub(super) fn start(agents: Arc<Agents>) {
    tokio::spawn(async move {
        let ctx = &agents.ctx;
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut retry = BTreeMap::<String, (Instant, Duration)>::new();
        loop {
            tokio::select! {
                _ = ctx.cancel.cancelled() => return,
                _ = tick.tick() => {}
            }
            let Ok(rows) = select(ctx, "instr(target,?1)>0", "/".into()).await else {
                continue;
            };
            let mut groups = BTreeMap::<String, Vec<Row>>::new();
            for row in rows {
                if let Some((host, _)) = row.target.split_once('/') {
                    groups.entry(host.to_owned()).or_default().push(row);
                }
            }
            retry.retain(|host, _| groups.contains_key(host));
            groups.retain(|host, _| retry.get(host).is_none_or(|(at, _)| *at <= Instant::now()));
            let mut results = futures::stream::iter(groups.into_iter().map(|(host, rows)| {
                let a = &agents;
                async move {
                    let result = refresh(a, ctx, &host, &rows).await;
                    (host, result)
                }
            }))
            .buffer_unordered(8);
            while let Some((host, result)) = results.next().await {
                match result {
                    Ok(changed) => {
                        retry.remove(&host);
                        if changed {
                            recheck(&agents, ctx).await;
                        }
                    }
                    Err(e) => {
                        let delay = retry.get(&host).map_or(Duration::from_secs(2), |(_, d)| {
                            (*d * 2).min(Duration::from_secs(30))
                        });
                        tracing::debug!(%host, "retrying subscription observation: {}", e.message);
                        retry.insert(host, (Instant::now() + delay, delay));
                    }
                }
            }
        }
    });
}
