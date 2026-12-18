//! Replication of the cluster record behind [`ClusterLog`] (D11).
//!
//! v1 is [`LwwLog`]: last-write-wins entries flooded over links. Raft
//! (`openraft`) can replace it later: callers only hold an
//! `Arc<dyn ClusterLog>` and already handle [`ProposeError::Unavailable`]
//! when a local commit fails.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use paseo_core::db::Db;
use paseo_core::ids::now_ms;
use paseo_core::{ApiError, lock};
use rusqlite::params;
use tokio::sync::{mpsc, watch};

use crate::state::{ClusterCmd, ClusterState, Entry};

#[derive(Debug, thiserror::Error)]
pub enum ProposeError {
    /// The log could not commit the change, for example after a storage failure.
    #[error("cluster unavailable: {0}")]
    Unavailable(String),
    #[error("{0}")]
    Rejected(String),
}

impl From<ProposeError> for ApiError {
    fn from(e: ProposeError) -> Self {
        match e {
            ProposeError::Unavailable(m) => ApiError::unavailable(m),
            ProposeError::Rejected(m) => ApiError::conflict(m),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Committed {
    /// False when the command was already reflected (or lost to a tombstone).
    pub changed: bool,
}

#[async_trait]
pub trait ClusterLog: Send + Sync {
    async fn propose(&self, cmd: ClusterCmd) -> Result<Committed, ProposeError> {
        self.propose_all(vec![cmd]).await
    }
    /// Commit several commands at once: watchers and neighbours see all of
    /// them or none. Rejects the whole batch when one command is rejected.
    async fn propose_all(&self, cmds: Vec<ClusterCmd>) -> Result<Committed, ProposeError>;
    /// Merge entries received from neighbour `from` (`None`: not over a
    /// link). Returns those that changed.
    async fn merge_remote(
        &self,
        entries: Vec<Entry>,
        from: Option<String>,
    ) -> anyhow::Result<Vec<Entry>>;
    /// Forget the whole record (this host left its cluster).
    async fn reset(&self) -> anyhow::Result<()>;
    /// Committed view only.
    fn state(&self) -> ClusterState;
    fn watch(&self) -> watch::Receiver<ClusterState>;
}

/// Entries that changed locally and must be flooded to neighbours.
/// `from` is the neighbour they came from (no need to send them back).
pub struct Flood {
    pub entries: Vec<Entry>,
    pub from: Option<String>,
}

// Keep the address in the same SQLite row as the link. Older builds read
// the flattened Entry and ignore the extra field. Only Entry goes on the wire.
#[derive(serde::Deserialize, serde::Serialize)]
struct StoredEntry {
    #[serde(flatten)]
    entry: Entry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_dial: Option<String>,
}

struct Inner {
    state: ClusterState,
    last_at: i64,
}

pub struct LwwLog {
    db: Db,
    host_id: String,
    inner: Arc<Mutex<Inner>>,
    tx: watch::Sender<ClusterState>,
    flood: mpsc::UnboundedSender<Flood>,
}

/// Table `cluster_entries`: part of the crate's baseline step
/// ([`crate::runtime::MIGRATIONS`]).
pub(crate) fn init_schema(c: &rusqlite::Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS cluster_entries (key TEXT PRIMARY KEY, entry TEXT NOT NULL);",
    )?;
    Ok(())
}

impl LwwLog {
    pub fn open(db: &Db, host_id: &str) -> anyhow::Result<(Self, mpsc::UnboundedReceiver<Flood>)> {
        db.migrate(&[&crate::runtime::MIGRATIONS])?;
        let state = db.with(|c| {
            let mut s = c.prepare("SELECT entry FROM cluster_entries")?;
            let rows = s.query_map([], |r| r.get::<_, String>(0))?;
            let mut state = ClusterState::default();
            for row in rows {
                match serde_json::from_str::<StoredEntry>(&row?) {
                    Ok(StoredEntry { entry, local_dial }) => {
                        if let Some(address) = local_dial {
                            state.local_dials.insert(entry.key.clone(), address);
                        }
                        state.merge(entry);
                    }
                    Err(e) => tracing::warn!("skipping unreadable cluster entry: {e}"),
                }
            }
            Ok(state)
        })?;
        let last_at = state
            .entries()
            .filter(|e| e.origin == host_id)
            .map(|e| e.at)
            .max()
            .unwrap_or(0);
        let (tx, _) = watch::channel(state.clone());
        let (flood, rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Mutex::new(Inner { state, last_at }));
        Ok((
            Self {
                db: db.clone(),
                host_id: host_id.into(),
                inner,
                tx,
                flood,
            },
            rx,
        ))
    }

    fn persist(
        c: &mut rusqlite::Connection,
        next: &ClusterState,
        changed: &[Entry],
    ) -> anyhow::Result<()> {
        let tx = c.transaction()?;
        for entry in changed {
            let stored = StoredEntry {
                entry: entry.clone(),
                local_dial: next.local_dials.get(&entry.key).cloned(),
            };
            tx.execute(
                "INSERT OR REPLACE INTO cluster_entries (key, entry) VALUES (?1, ?2)",
                params![entry.key, serde_json::to_string(&stored)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[async_trait]
impl ClusterLog for LwwLog {
    async fn propose_all(&self, cmds: Vec<ClusterCmd>) -> Result<Committed, ProposeError> {
        let (inner, updates, flood, host) = (
            self.inner.clone(),
            self.tx.clone(),
            self.flood.clone(),
            self.host_id.clone(),
        );
        // The blocking operation owns commit and publication together. Cancelling
        // its caller cannot leave a durable commit invisible or unflooded.
        self.db
            .call(move |c| {
                // The DB connection serializes writers. Readers can keep using
                // the committed view while SQLite writes the next one.
                let (mut next, mut last_at) = {
                    let g = lock(&inner);
                    (g.state.clone(), g.last_at)
                };
                let mut changed = Vec::new();
                for cmd in cmds {
                    let at = now_ms().max(last_at + 1);
                    let local_dial = match &cmd {
                        ClusterCmd::AddLink { dial_address, .. } => dial_address.clone(),
                        _ => None,
                    };
                    let entry = match cmd.into_entry(&next, at, &host) {
                        Ok(entry) => entry,
                        Err(e) => return Ok(Err(ProposeError::Rejected(e))),
                    };
                    last_at = at;
                    if next.merge(entry.clone()) {
                        if let Some(address) = local_dial {
                            next.local_dials.insert(entry.key.clone(), address);
                        }
                        changed.push(entry);
                    }
                }
                if changed.is_empty() {
                    return Ok(Ok(Committed { changed: false }));
                }
                Self::persist(c, &next, &changed)?;
                *lock(&inner) = Inner {
                    state: next.clone(),
                    last_at,
                };
                updates.send_replace(next);
                let _ = flood.send(Flood {
                    entries: changed,
                    from: None,
                });
                Ok(Ok(Committed { changed: true }))
            })
            .await
            .map_err(|e| ProposeError::Unavailable(e.to_string()))?
    }

    async fn merge_remote(
        &self,
        entries: Vec<Entry>,
        from: Option<String>,
    ) -> anyhow::Result<Vec<Entry>> {
        let (inner, updates, flood) = (self.inner.clone(), self.tx.clone(), self.flood.clone());
        self.db
            .call(move |c| {
                let mut next = lock(&inner).state.clone();
                let changed: Vec<Entry> = entries
                    .into_iter()
                    .filter(|e| next.merge(e.clone()))
                    .collect();
                if !changed.is_empty() {
                    Self::persist(c, &next, &changed)?;
                    lock(&inner).state = next.clone();
                    updates.send_replace(next);
                    let _ = flood.send(Flood {
                        entries: changed.clone(),
                        from,
                    });
                }
                Ok(changed)
            })
            .await
    }

    /// Serialize reset with commits, keeping the host's logical clock.
    async fn reset(&self) -> anyhow::Result<()> {
        let (inner, updates) = (self.inner.clone(), self.tx.clone());
        self.db
            .call(move |c| {
                c.execute("DELETE FROM cluster_entries", [])?;
                lock(&inner).state = ClusterState::default();
                updates.send_replace(ClusterState::default());
                Ok(())
            })
            .await
    }

    fn state(&self) -> ClusterState {
        lock(&self.inner).state.clone()
    }

    fn watch(&self) -> watch::Receiver<ClusterState> {
        self.tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn failed_writes_never_publish_or_flood() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        let (log, mut floods) = LwwLog::open(&db, "h1")?;
        let updates = log.watch();
        db.with(|c| {
            c.execute_batch("CREATE TRIGGER reject_entry BEFORE INSERT ON cluster_entries BEGIN SELECT RAISE(FAIL, 'disk failure'); END;")?;
            Ok(())
        })?;
        let member = || ClusterCmd::AddMember {
            host_id: "h2".into(),
            name: "two".into(),
            address: None,
        };
        assert!(matches!(
            log.propose(member()).await,
            Err(ProposeError::Unavailable(_))
        ));
        let entry = member()
            .into_entry(&ClusterState::default(), 1, "h2")
            .map_err(anyhow::Error::msg)?;
        assert!(
            log.merge_remote(vec![entry], Some("h2".into()))
                .await
                .is_err()
        );
        assert_eq!(log.state(), ClusterState::default());
        assert!(!updates.has_changed()?);
        assert!(floods.try_recv().is_err());
        let (reopened, _) = LwwLog::open(&db, "h1")?;
        assert_eq!(reopened.state(), log.state());
        db.with(|c| {
            c.execute_batch("DROP TRIGGER reject_entry")?;
            Ok(())
        })?;
        assert!(log.propose(member()).await?.changed);
        assert!(updates.has_changed()?);
        assert_eq!(floods.try_recv()?.entries.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_joined_member_name_survives_a_restart() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("paseo.db");
        {
            let db = Db::open(&path)?;
            let (log, _rx) = LwwLog::open(&db, "creator")?;
            log.propose(ClusterCmd::AddMember {
                host_id: "m1".into(),
                name: "m1pro".into(),
                address: None,
            })
            .await?;
        }
        let db = Db::open(&path)?;
        let (log, _rx) = LwwLog::open(&db, "creator")?;
        assert_eq!(
            log.state().member("m1").map(|m| m.name),
            Some("m1pro".to_string())
        );
        Ok(())
    }

    #[tokio::test]
    async fn propose_persists_and_floods() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        let (log, mut rx) = LwwLog::open(&db, "h1")?;
        let r = log
            .propose(ClusterCmd::AddMember {
                host_id: "h1".into(),
                name: "one".into(),
                address: None,
            })
            .await?;
        assert!(r.changed);
        let r = log
            .propose(ClusterCmd::AddMember {
                host_id: "h1".into(),
                name: "renamed".into(),
                address: None,
            })
            .await?;
        assert!(r.changed);
        assert_eq!(rx.recv().await.map(|f| f.entries.len()), Some(1));
        let (reopened, _) = LwwLog::open(&db, "h1")?;
        assert_eq!(reopened.state(), log.state());
        assert_eq!(
            reopened.state().member("h1").map(|m| m.name),
            Some("renamed".into())
        );
        let again = log
            .merge_remote(log.state().entries().cloned().collect(), Some("h2".into()))
            .await?;
        assert!(again.is_empty());
        Ok(())
    }

    /// A merge while `reset` waits for the database must not leave rows on
    /// disk that memory no longer holds (review: reset raced persist).
    #[tokio::test]
    async fn reset_and_a_concurrent_merge_agree_on_disk() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        let (log, _rx) = LwwLog::open(&db, "h1")?;
        let log = Arc::new(log);
        let member = |id: &str| ClusterCmd::AddMember {
            host_id: id.into(),
            name: id.into(),
            address: None,
        };
        log.propose(member("h1")).await?;
        // Hold the connection so reset's database step waits.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (locked_tx, locked) = std::sync::mpsc::channel::<()>();
        let holder = {
            let db = db.clone();
            std::thread::spawn(move || {
                db.with(|_| {
                    let _ = locked_tx.send(());
                    let _ = held.recv();
                    Ok(())
                })
            })
        };
        locked.recv()?;
        let resetting = tokio::spawn({
            let log = log.clone();
            async move { log.reset().await }
        });
        // Let reset queue its database step, then let it run to the end
        // without letting the reset task resume (this runtime has one thread).
        tokio::time::sleep(Duration::from_millis(20)).await;
        release.send(())?;
        holder
            .join()
            .map_err(|_| anyhow::anyhow!("holder panicked"))??;
        std::thread::sleep(Duration::from_millis(100));
        let late = member("h2")
            .into_entry(&ClusterState::default(), now_ms(), "h2")
            .map_err(|e| anyhow::anyhow!(e))?;
        // Start the merge (memory, then its write is queued), and block this
        // thread so the write runs before the reset task can resume.
        let mut merging = Box::pin(log.merge_remote(vec![late], Some("h2".into())));
        assert!(futures::poll!(&mut merging).is_pending());
        std::thread::sleep(Duration::from_millis(100));
        merging.await?;
        resetting.await??;
        let (reopened, _) = LwwLog::open(&db, "h1")?;
        assert_eq!(reopened.state(), log.state());
        assert!(reopened.state().member("h1").is_none());
        Ok(())
    }
}
