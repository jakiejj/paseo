//! The change log (D3). Every state change a client can subscribe to is a row
//! here with one global `seq`. Subscribers resume with `from`; if the range was
//! pruned (or `from` is ahead of this log, e.g. after a database reset) they get
//! a fresh snapshot instead.
//!
//! Write a table row and its change in one transaction with [`ChangeLog::write`]:
//! both commit together, and live subscribers get the change after the commit,
//! in seq order. [`ChangeLog::emit`] is the same with nothing else in the
//! transaction.
//!
//! Seq rule for subscribers: the subscribe reply carries `seq`; every delta that
//! follows has a larger seq. Store the seq of the last delta applied (or the
//! reply's when none) as the resume point.

use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use paseo_protocol::CollectionDelta;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::mpsc;

use crate::db::Db;
use crate::ids::now_ms;
use crate::registry::{SubEvent, Subscription};
use crate::{ApiResult, internal};

/// Keep this long of history for resume.
const RETAIN_MS: i64 = 24 * 60 * 60 * 1000;
/// Keep at most this many rows, whatever their age, so a busy day cannot
/// grow the table without bound. One global cap rather than one per topic:
/// `pruned_through` is a single seq, and a per-topic cap would punch holes
/// in other topics' ranges that `since` cannot see.
const MAX_ROWS: i64 = 100_000;

#[derive(Debug, Clone)]
pub struct Change {
    pub seq: u64,
    pub topic: String,
    pub key: String,
    pub delta: Value,
}

#[derive(Clone)]
pub struct ChangeLog {
    db: Db,
    tx: broadcast::Sender<Change>,
    /// Last seq handed out; only touched under the db lock.
    next: Arc<AtomicU64>,
    /// Last committed (and broadcast) seq.
    committed: Arc<AtomicU64>,
    pruned_through: Arc<AtomicU64>,
}

/// A database transaction that can also append changes. Derefs to the
/// [`rusqlite::Connection`] for table writes. Created by [`ChangeLog::write`].
pub struct ChangeTx<'a> {
    tx: Transaction<'a>,
    log: &'a ChangeLog,
    pending: Vec<Change>,
}

impl Deref for ChangeTx<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.tx
    }
}

impl ChangeTx<'_> {
    /// Append a change; it commits with the transaction and is broadcast after.
    /// `key` scopes it inside the topic (an agent id for `agent.timeline`, `""`
    /// for topic-wide collections). Returns its seq.
    pub fn emit(&mut self, topic: &str, key: &str, delta: Value) -> anyhow::Result<u64> {
        let seq = self.log.next.fetch_add(1, Ordering::SeqCst) + 1;
        self.tx.execute(
            "INSERT INTO changes (seq, topic, key, delta, at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![seq as i64, topic, key, delta.to_string(), now_ms()],
        )?;
        self.pending.push(Change {
            seq,
            topic: topic.into(),
            key: key.into(),
            delta,
        });
        Ok(seq)
    }

    /// Emit `{op:"upsert", item}` on a collection topic (key `""`).
    pub fn upsert(&mut self, topic: &str, item: &impl Serialize) -> anyhow::Result<u64> {
        self.emit(topic, "", CollectionDelta::upsert(item)?)
    }

    /// Emit `{op:"remove", id}` on a collection topic (key `""`).
    pub fn remove(&mut self, topic: &str, id: &str) -> anyhow::Result<u64> {
        self.emit(topic, "", CollectionDelta::remove(id))
    }
}

/// Tables `changes` and `meta`: part of core's baseline step
/// ([`crate::ctx::MIGRATIONS`]).
pub(crate) fn create_schema(c: &rusqlite::Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS changes (
            seq INTEGER PRIMARY KEY,
            topic TEXT NOT NULL,
            key TEXT NOT NULL,
            delta TEXT NOT NULL,
            at INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS changes_topic_key ON changes(topic, key, seq);
         CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);",
    )?;
    Ok(())
}

impl ChangeLog {
    pub fn open(db: &Db) -> anyhow::Result<Self> {
        db.migrate(&[&crate::ctx::MIGRATIONS])?;
        let (seq, pruned) = db.with(|c| {
            let seq: i64 = c.query_row("SELECT COALESCE(MAX(seq), 0) FROM changes", [], |r| {
                r.get(0)
            })?;
            let meta_seq: i64 = c
                .query_row("SELECT v FROM meta WHERE k='seq'", [], |r| {
                    r.get::<_, String>(0)
                })
                .map(|s| s.parse().unwrap_or(0))
                .unwrap_or(0);
            let pruned: i64 = c
                .query_row("SELECT v FROM meta WHERE k='pruned_through'", [], |r| {
                    r.get::<_, String>(0)
                })
                .map(|s| s.parse().unwrap_or(0))
                .unwrap_or(0);
            Ok((seq.max(meta_seq) as u64, pruned as u64))
        })?;
        Ok(Self {
            db: db.clone(),
            tx: broadcast::channel(4096).0,
            next: Arc::new(AtomicU64::new(seq)),
            committed: Arc::new(AtomicU64::new(seq)),
            pruned_through: Arc::new(AtomicU64::new(pruned)),
        })
    }

    /// The last committed seq.
    pub fn current_seq(&self) -> u64 {
        self.committed.load(Ordering::SeqCst)
    }

    /// Run `f` in one transaction on the blocking pool. Changes appended with
    /// [`ChangeTx::emit`] commit with `f`'s table writes and are broadcast after
    /// the commit, in seq order. If `f` fails, everything rolls back and no
    /// change is broadcast.
    pub async fn write<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut ChangeTx<'_>) -> anyhow::Result<T> + Send + 'static,
    {
        let this = self.clone();
        self.db
            .call(move |c| {
                // The db lock is held for this whole closure, so seqs are
                // assigned, committed and broadcast in one order.
                let start = this.next.load(Ordering::SeqCst);
                let mut ct = ChangeTx {
                    tx: c.transaction()?,
                    log: &this,
                    pending: vec![],
                };
                let out = match f(&mut ct) {
                    Ok(v) => v,
                    Err(e) => {
                        this.next.store(start, Ordering::SeqCst);
                        return Err(e);
                    }
                };
                let ChangeTx { tx, pending, .. } = ct;
                if let Err(e) = tx.commit() {
                    this.next.store(start, Ordering::SeqCst);
                    return Err(e.into());
                }
                if let Some(last) = pending.last() {
                    this.committed.store(last.seq, Ordering::SeqCst);
                }
                for ch in pending {
                    let _ = this.tx.send(ch);
                }
                Ok(out)
            })
            .await
    }

    /// Persist and broadcast one delta. Prefer [`ChangeLog::write`] when the
    /// delta describes a table write, so both commit together.
    pub async fn emit(&self, topic: &str, key: &str, delta: Value) -> anyhow::Result<u64> {
        let (topic, key) = (topic.to_string(), key.to_string());
        self.write(move |tx| tx.emit(&topic, &key, delta)).await
    }

    /// [`ChangeTx::upsert`] in its own transaction.
    pub async fn upsert(&self, topic: &str, item: &impl Serialize) -> anyhow::Result<u64> {
        self.emit(topic, "", CollectionDelta::upsert(item)?).await
    }

    /// [`ChangeTx::remove`] in its own transaction.
    pub async fn remove(&self, topic: &str, id: &str) -> anyhow::Result<u64> {
        self.emit(topic, "", CollectionDelta::remove(id)).await
    }

    /// Changes after `from` for a topic/key, or `None` when the log cannot
    /// resume from there: part of the range was pruned, or `from` is ahead of
    /// this log (database reset).
    pub async fn since(
        &self,
        topic: &str,
        key: Option<&str>,
        from: u64,
    ) -> anyhow::Result<Option<Vec<Change>>> {
        let this = self.clone();
        let (topic, key) = (topic.to_string(), key.map(str::to_string));
        self.db
            .call(move |c| {
                // Checked under the db lock, so prune and write cannot move
                // these between the check and the query.
                if from < this.pruned_through.load(Ordering::SeqCst)
                    || from > this.committed.load(Ordering::SeqCst)
                {
                    return Ok(None);
                }
                let mut out = vec![];
                let mut stmt = c.prepare(
                    "SELECT seq, key, delta FROM changes WHERE topic=?1 AND seq>?2 AND (?3 IS NULL OR key=?3) ORDER BY seq",
                )?;
                let rows = stmt.query_map(params![topic, from as i64, key], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                })?;
                for row in rows {
                    let (seq, key, delta) = row?;
                    out.push(Change { seq: seq as u64, topic: topic.clone(), key, delta: serde_json::from_str(&delta)? });
                }
                Ok(Some(out))
            })
            .await
    }

    pub fn listen(&self) -> broadcast::Receiver<Change> {
        self.tx.subscribe()
    }

    /// How many live listeners the log has (one per running subscription).
    pub fn listener_count(&self) -> usize {
        self.tx.receiver_count()
    }

    /// Delete history older than a day and rows past [`MAX_ROWS`]. Run
    /// periodically ([`ChangeLog::spawn_pruner`]).
    pub async fn prune(&self) -> anyhow::Result<()> {
        self.prune_with(now_ms() - RETAIN_MS, MAX_ROWS).await
    }

    /// Delete every row up to the newest one that is older than `cutoff_ms`
    /// or not among the newest `max_rows`. Deletes a prefix of seqs, so
    /// `pruned_through` alone says which `from` values can still resume.
    async fn prune_with(&self, cutoff_ms: i64, max_rows: i64) -> anyhow::Result<()> {
        let this = self.clone();
        self.db
            .call(move |c| {
                let by_age: Option<i64> = c.query_row(
                    "SELECT MAX(seq) FROM changes WHERE at < ?1",
                    [cutoff_ms],
                    |r| r.get(0),
                )?;
                let by_count: Option<i64> = c
                    .query_row(
                        "SELECT seq FROM changes ORDER BY seq DESC LIMIT 1 OFFSET ?1",
                        [max_rows],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(max) = by_age.max(by_count) {
                    c.execute("DELETE FROM changes WHERE seq <= ?1", [max])?;
                    c.execute(
                        "INSERT OR REPLACE INTO meta (k, v) VALUES ('pruned_through', ?1)",
                        [max.to_string()],
                    )?;
                    this.pruned_through.store(max as u64, Ordering::SeqCst);
                }
                c.execute(
                    "INSERT OR REPLACE INTO meta (k, v) VALUES ('seq', ?1)",
                    [this.committed.load(Ordering::SeqCst).to_string()],
                )?;
                Ok(())
            })
            .await
    }

    pub fn spawn_pruner(&self, cancel: tokio_util::sync::CancellationToken) {
        let this = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(600));
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tick.tick() => {
                        if let Err(e) = this.prune().await {
                            tracing::warn!("change log prune failed: {e}");
                        }
                    }
                }
            }
        });
    }

    /// Standard subscription for a topic backed by this log.
    ///
    /// Listens first, then either replays from `from` or takes a snapshot, so
    /// nothing emitted in between is lost. `key = None` follows every key. The
    /// reply seq is `from` on resume (the backlog follows as deltas) and the
    /// log position on a snapshot.
    pub async fn subscribe(
        &self,
        topic: &str,
        key: Option<&str>,
        from: Option<u64>,
        snapshot: BoxFuture<'static, ApiResult<Value>>,
    ) -> ApiResult<Subscription> {
        let rx = self.listen();
        let resumed = match from {
            Some(from) => self
                .since(topic, key, from)
                .await
                .map_err(internal)?
                .map(|list| (from, list)),
            None => None,
        };
        let (snap, reply_seq, live_after, backlog) = match resumed {
            Some((from, list)) => {
                // Live events up to the last backlog delta are already in it.
                let last = list.last().map(|c| c.seq).unwrap_or(from);
                (None, from, last, list)
            }
            None => {
                let seq = self.current_seq();
                (Some(snapshot.await?), seq, seq, vec![])
            }
        };
        let topic_s = topic.to_string();
        let key_s = key.map(str::to_string);
        let backlog = futures::stream::iter(backlog.into_iter().map(|c| SubEvent::Delta {
            seq: c.seq,
            delta: c.delta,
        }));
        let live = broadcast_events(rx, move |c: Change| {
            (c.seq > live_after
                && c.topic == topic_s
                && key_s.as_deref().is_none_or(|k| k == c.key))
            .then_some(SubEvent::Delta {
                seq: c.seq,
                delta: c.delta,
            })
        });
        Ok(Subscription {
            snapshot: snap,
            seq: reply_seq,
            binary: false,
            watch: None,
            events: backlog.chain(live).boxed(),
        })
    }
}

/// Turn a broadcast receiver into subscription events. `map` picks and
/// converts the values to forward (`None` skips one). When the receiver lags,
/// the stream yields [`SubEvent::Resync`] and ends (the client must resubscribe);
/// it ends quietly when the sender is dropped.
pub fn broadcast_events<T, F>(rx: broadcast::Receiver<T>, map: F) -> BoxStream<'static, SubEvent>
where
    T: Clone + Send + 'static,
    F: FnMut(T) -> Option<SubEvent> + Send + 'static,
{
    futures::stream::unfold(Some((rx, map)), |state| async move {
        let (mut rx, mut map) = state?;
        loop {
            match rx.recv().await {
                Ok(v) => {
                    if let Some(ev) = map(v) {
                        return Some((ev, Some((rx, map))));
                    }
                }
                Err(RecvError::Lagged(_)) => return Some((SubEvent::Resync, None)),
                Err(RecvError::Closed) => return None,
            }
        }
    })
    .boxed()
}

/// Subscription events from an mpsc receiver; ends when every sender is dropped.
pub fn channel_events(rx: mpsc::Receiver<SubEvent>) -> BoxStream<'static, SubEvent> {
    futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|e| (e, rx)) }).boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn resume_and_snapshot() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        let log = ChangeLog::open(&db)?;
        log.emit("t", "a", json!(1)).await?;
        let s2 = log.emit("t", "b", json!(2)).await?;
        log.emit("t", "a", json!(3)).await?;
        let since = log.since("t", Some("a"), 0).await?.unwrap_or_default();
        assert_eq!(since.len(), 2);
        let mut sub = log
            .subscribe("t", None, Some(s2), Box::pin(async { Ok(json!(null)) }))
            .await?;
        assert!(sub.snapshot.is_none());
        log.emit("t", "c", json!(4)).await?;
        let mut got = vec![];
        for _ in 0..2 {
            if let Some(SubEvent::Delta { delta, .. }) = sub.events.next().await {
                got.push(delta);
            }
        }
        assert_eq!(got, vec![json!(3), json!(4)]);
        assert_eq!(sub.seq, s2, "resume reply seq is the resume point");
        Ok(())
    }

    #[tokio::test]
    async fn resume_ahead_of_log_gets_snapshot() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        let log = ChangeLog::open(&db)?;
        log.emit("t", "a", json!(1)).await?;
        let sub = log
            .subscribe(
                "t",
                None,
                Some(50_000),
                Box::pin(async { Ok(json!(["snap"])) }),
            )
            .await?;
        assert_eq!(sub.snapshot, Some(json!(["snap"])));
        assert_eq!(sub.seq, 1);
        Ok(())
    }

    #[tokio::test]
    async fn collection_helpers_emit_standard_deltas() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        let log = ChangeLog::open(&db)?;
        let mut rx = log.listen();
        log.upsert("things", &json!({"id": "a"})).await?;
        log.write(|tx| tx.remove("things", "a")).await?;
        let up = rx.try_recv()?;
        assert_eq!((up.topic.as_str(), up.key.as_str()), ("things", ""));
        assert_eq!(up.delta, json!({"op": "upsert", "item": {"id": "a"}}));
        assert_eq!(rx.try_recv()?.delta, json!({"op": "remove", "id": "a"}));
        Ok(())
    }

    #[tokio::test]
    async fn broadcast_events_resync_on_lag_and_end_on_close() {
        let (tx, rx) = broadcast::channel::<u64>(2);
        let mut s = broadcast_events(rx, |v| {
            (v % 2 == 0).then_some(SubEvent::Delta {
                seq: v,
                delta: json!(v),
            })
        });
        let _ = tx.send(1);
        let _ = tx.send(2);
        assert!(matches!(
            s.next().await,
            Some(SubEvent::Delta { seq: 2, .. })
        ));
        for v in 0..5 {
            let _ = tx.send(v);
        }
        assert!(matches!(s.next().await, Some(SubEvent::Resync)));
        assert!(s.next().await.is_none(), "ends after a resync");

        let (tx, rx) = broadcast::channel::<u64>(4);
        let mut s = broadcast_events(rx, |_| Some(SubEvent::Resync));
        drop(tx);
        assert!(s.next().await.is_none());
    }

    #[tokio::test]
    async fn channel_events_end_with_senders() {
        let (tx, rx) = mpsc::channel(4);
        let mut s = channel_events(rx);
        let _ = tx.send(SubEvent::Bytes("x".into())).await;
        drop(tx);
        assert!(matches!(s.next().await, Some(SubEvent::Bytes(_))));
        assert!(s.next().await.is_none());
    }

    #[tokio::test]
    async fn write_commits_table_and_change_together() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        db.with(|c| Ok(c.execute_batch("CREATE TABLE t (v INTEGER)")?))?;
        let log = ChangeLog::open(&db)?;
        let mut rx = log.listen();
        // A failing write rolls back the row and the change, and reuses no seq.
        let r: anyhow::Result<()> = log
            .write(|tx| {
                tx.execute("INSERT INTO t (v) VALUES (1)", [])?;
                tx.emit("t", "", json!(1))?;
                anyhow::bail!("nope")
            })
            .await;
        assert!(r.is_err());
        assert_eq!(log.current_seq(), 0);
        assert!(rx.try_recv().is_err());
        let seq = log
            .write(|tx| {
                tx.execute("INSERT INTO t (v) VALUES (2)", [])?;
                tx.emit("t", "", json!(2))
            })
            .await?;
        assert_eq!(seq, 1);
        assert_eq!(log.current_seq(), 1);
        assert_eq!(rx.try_recv()?.seq, 1);
        let rows: i64 =
            db.with(|c| Ok(c.query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))?))?;
        assert_eq!(rows, 1);
        assert_eq!(log.since("t", None, 0).await?.unwrap_or_default().len(), 1);
        Ok(())
    }

    fn rows(db: &Db) -> anyhow::Result<i64> {
        db.with(|c| Ok(c.query_row("SELECT COUNT(*) FROM changes", [], |r| r.get(0))?))
    }

    #[tokio::test]
    async fn prune_by_age_forces_a_snapshot_and_survives_reopen() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        let log = ChangeLog::open(&db)?;
        for i in 0..3 {
            log.emit("t", "", json!(i)).await?;
        }
        // Age the first two rows past the cutoff.
        db.with(|c| Ok(c.execute("UPDATE changes SET at = 0 WHERE seq <= 2", [])?))?;
        log.prune().await?;
        assert_eq!(rows(&db)?, 1);
        assert!(log.since("t", None, 1).await?.is_none(), "range pruned");
        let rest = log.since("t", None, 2).await?.unwrap_or_default();
        assert_eq!(rest.iter().map(|c| c.seq).collect::<Vec<_>>(), vec![3]);
        let sub = log
            .subscribe("t", None, Some(0), Box::pin(async { Ok(json!("snap")) }))
            .await?;
        assert_eq!(sub.snapshot, Some(json!("snap")));

        // Prune everything: seq and pruned_through come back from `meta`.
        db.with(|c| Ok(c.execute("UPDATE changes SET at = 0", [])?))?;
        log.prune().await?;
        assert_eq!(rows(&db)?, 0);
        let log = ChangeLog::open(&db)?;
        assert_eq!(log.current_seq(), 3);
        assert!(log.since("t", None, 2).await?.is_none());
        assert_eq!(log.since("t", None, 3).await?.map(|v| v.len()), Some(0));
        assert_eq!(log.emit("t", "", json!(4)).await?, 4, "seq never reused");
        Ok(())
    }

    #[tokio::test]
    async fn prune_caps_rows_across_topics() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        let log = ChangeLog::open(&db)?;
        for i in 0..10 {
            log.emit(if i % 2 == 0 { "a" } else { "b" }, "", json!(i))
                .await?;
        }
        // Nothing is old enough; the cap alone keeps the newest four.
        log.prune_with(0, 4).await?;
        assert_eq!(rows(&db)?, 4);
        assert!(log.since("a", None, 5).await?.is_none());
        let a = log.since("a", None, 6).await?.unwrap_or_default();
        assert_eq!(a.iter().map(|c| c.seq).collect::<Vec<_>>(), vec![7, 9]);
        // Under the cap: nothing more goes.
        log.prune_with(0, 4).await?;
        assert_eq!(rows(&db)?, 4);
        Ok(())
    }
}
