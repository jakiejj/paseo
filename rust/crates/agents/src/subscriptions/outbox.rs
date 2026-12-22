//! Acknowledge a lifecycle event only after saving the exact prompt, including
//! its operation key. Retrying with a new title or a newer reply would conflict
//! with a prompt that was accepted but whose acknowledgment was lost.
use super::*;
use paseo_core::ids::now_ms;
use rusqlite::OptionalExtension;
use std::time::Duration;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Message {
    pub host: String,
    pub text: String,
    pub from: NoticeFrom,
    pub op: String,
}

pub(super) async fn enqueue(
    agents: &Agents,
    ctx: &Ctx,
    subscription: Option<&str>,
    subscriber: &str,
    message: Message,
) -> bool {
    let mut delay = Duration::from_millis(100);
    loop {
        let id = subscription.map(str::to_owned);
        let to = subscriber.to_owned();
        let msg = message.clone();
        let saved = ctx.db.call(move |c| {
            // Leave the initial attempt time to finish before a retry.
            let sql = "INSERT INTO agent_subscription_outbox(op, subscription_id, subscriber, payload, retry_at)
                 SELECT ?1, ?2, ?3, ?4, ?5 WHERE ?2 IS NULL OR EXISTS(SELECT 1 FROM agent_subscriptions WHERE id=?2)
                 ON CONFLICT(op) DO NOTHING";
            let payload = serde_json::to_string(&msg)?;
            Ok(c.execute(sql, params![msg.op, id, to, payload, now_ms() + 6000])?)
        }).await;
        match saved {
            Ok(0) => return true,
            Ok(_) => break,
            Err(e) => tracing::warn!("saving subscription notice: {e}"),
        }
        tokio::select! {
            _ = ctx.cancel.cancelled() => return false,
            _ = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(Duration::from_secs(5));
    }
    attempt(agents, ctx, subscriber, message, 0).await;
    true
}

async fn send(
    agents: &Agents,
    ctx: &Ctx,
    subscriber: &str,
    msg: &Message,
) -> Result<(), Undelivered> {
    let Some((host, id)) = subscriber.split_once('/') else {
        return Err(Undelivered::Gone);
    };
    if host == ctx.host_id {
        return notify(
            agents,
            &msg.host,
            id,
            msg.text.clone(),
            msg.from.clone(),
            msg.op.clone(),
        )
        .await;
    }
    let params = json!({"id":id,"text":msg.text,"from":msg.from,"op":msg.op});
    let route = crate::runtime::Route::Notice {
        host: host.to_owned(),
        params,
    };
    match tokio::time::timeout(Duration::from_secs(5), route.run(ctx)).await {
        Ok(Ok(v)) if v["gone"] == true => Err(Undelivered::Gone),
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) if e.code == "host_removed" => Err(Undelivered::Gone),
        Ok(Err(e)) => Err(Undelivered::Failed(e)),
        Err(_) => Err(Undelivered::Failed(ApiError::unavailable(
            "subscription delivery timed out",
        ))),
    }
}

async fn attempt(agents: &Agents, ctx: &Ctx, subscriber: &str, msg: Message, attempts: u32) {
    let result = send(agents, ctx, subscriber, &msg).await;
    let op = msg.op;
    if let Err(Undelivered::Failed(e)) = &result {
        tracing::warn!(%subscriber, %op, "retrying subscription notice: {}", e.message);
    }
    let updated = ctx
        .db
        .call(move |c| {
            match result {
                Err(Undelivered::Failed(_)) => {
                    let retry = now_ms() + (1000_i64 << attempts.min(5));
                    c.execute(
                        "UPDATE agent_subscription_outbox SET retry_at=?2,
                     attempts=attempts+1 WHERE op=?1",
                        params![op, retry],
                    )?;
                }
                done => {
                    if matches!(done, Err(Undelivered::Gone)) {
                        c.execute(
                            "DELETE FROM agent_subscriptions WHERE id=(
                            SELECT subscription_id FROM agent_subscription_outbox WHERE op=?1
                         )",
                            [&op],
                        )?;
                    }
                    c.execute("DELETE FROM agent_subscription_outbox WHERE op=?1", [op])?;
                }
            }
            Ok(())
        })
        .await;
    if let Err(e) = updated {
        tracing::warn!("updating subscription outbox: {e}");
    }
}

async fn retry(agents: &Agents, ctx: &Ctx) -> anyhow::Result<()> {
    let due = ctx
        .db
        .call(|c| {
            let mut stmt = c.prepare(
                "SELECT op FROM agent_subscription_outbox
                                  WHERE retry_at <= ?1 ORDER BY rowid LIMIT 100",
            )?;
            let keys = stmt.query_map([now_ms()], |r| r.get::<_, String>(0))?;
            Ok(keys.collect::<Result<Vec<_>, _>>()?)
        })
        .await?;
    if due.is_empty() {
        return Ok(());
    }
    for op in due {
        // A prior network attempt can take seconds. An unsubscribe in
        // the meantime deletes its pending notices through the trigger.
        let entry = ctx
            .db
            .call(move |c| {
                let sql = "SELECT subscriber, payload, attempts
                           FROM agent_subscription_outbox WHERE op=?1";
                let row = c
                    .query_row(sql, [op], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, u32>(2)?,
                        ))
                    })
                    .optional()?;
                Ok(row)
            })
            .await?;
        if let Some((subscriber, raw, attempts)) = entry {
            let msg = serde_json::from_str(&raw)?;
            attempt(agents, ctx, &subscriber, msg, attempts).await;
        }
    }
    recheck(agents, ctx).await;
    Ok(())
}

pub(super) fn start(agents: Arc<Agents>) {
    tokio::spawn(async move {
        let ctx = &agents.ctx;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ctx.cancel.cancelled() => return,
                _ = tick.tick() => if let Err(e) = retry(&agents,ctx).await {
                    tracing::warn!("reading subscription outbox: {e}");
                }
            }
        }
    });
}
