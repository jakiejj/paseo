//! `forge_change_request_watches`: the watch records, one row each, in
//! the daemon's database.

use std::collections::HashMap;

use async_trait::async_trait;
use paseo_core::{ApiResult, Ctx, internal};
use rusqlite::params;

use super::{Record, WatchStore};

/// The session holder reads the same committed groups as the in-process
/// runtime. Reading the poller's state would race startup recovery and could
/// deadlock when a poll queues an agent message while holding its state lock.
pub enum WaitSource {
    Local(paseo_core::db::Db),
    Host(std::path::PathBuf),
}

#[async_trait]
impl paseo_core::agent_api::ChangeRequestWaits for WaitSource {
    async fn counts(&self) -> anyhow::Result<HashMap<String, usize>> {
        fn read(c: &rusqlite::Connection) -> anyhow::Result<HashMap<String, usize>> {
            // Only groups with a registered source are restored. A pending
            // digest can outlive the last watcher on a closed pull request.
            let mut q = c.prepare(
                "SELECT json_extract(w.value, '$.agent_id'), count(DISTINCT g.url)
                 FROM forge_change_request_watches g, json_each(g.record, '$.watchers') w
                 WHERE json_extract(g.record, '$.forge') = 'github'
                 GROUP BY 1",
            )?;
            Ok(
                q.query_map([], |row| Ok((row.get(0)?, row.get::<_, u32>(1)? as usize)))?
                    .collect::<Result<_, _>>()?,
            )
        }
        match self {
            Self::Local(db) => db.call(|c| read(c)).await,
            Self::Host(path) => {
                let path = path.clone();
                tokio::task::spawn_blocking(move || paseo_core::db::read_host(&path, read)).await?
            }
        }
    }
}

pub struct SqliteStore {
    pub ctx: Ctx,
}

#[async_trait]
impl WatchStore for SqliteStore {
    async fn load(&self) -> ApiResult<Vec<Record>> {
        let rows: Vec<String> = self
            .ctx
            .db
            .call(|c| {
                let mut q =
                    c.prepare("SELECT record FROM forge_change_request_watches ORDER BY position")?;
                let rows = q
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .map_err(internal)?;
        rows.iter()
            .map(|r| serde_json::from_str(r).map_err(internal))
            .collect()
    }

    async fn save(&self, records: &[Record]) -> ApiResult<()> {
        let rows = records
            .iter()
            .map(|r| {
                Ok((
                    r.group.url.clone(),
                    serde_json::to_string(r).map_err(internal)?,
                ))
            })
            .collect::<ApiResult<Vec<_>>>()?;
        self.ctx
            .db
            .call(move |c| {
                let tx = c.transaction()?;
                tx.execute("DELETE FROM forge_change_request_watches", [])?;
                for (i, (url, record)) in rows.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO forge_change_request_watches (position, url, record) VALUES (?1,?2,?3)",
                        params![i as i64, url, record],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })
            .await
            .map_err(internal)
    }
}
