//! `forge_change_request_watches`: the watch records, one row each, in
//! the daemon's database.

use async_trait::async_trait;
use paseo_core::{ApiResult, Ctx, internal};
use rusqlite::params;

use super::{Record, WatchStore};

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
