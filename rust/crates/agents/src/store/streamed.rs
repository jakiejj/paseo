use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::timeline::Append;

pub fn prepare(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS timeline_text (
            item_id TEXT NOT NULL,
            rev INTEGER NOT NULL,
            text TEXT NOT NULL,
            PRIMARY KEY (item_id, rev)) WITHOUT ROWID;
         DELETE FROM timeline_text WHERE item_id NOT IN (SELECT id FROM timeline_items WHERE done=0);",
    )?;
    Ok(())
}

pub fn append(c: &Connection, a: &Append) -> anyhow::Result<()> {
    let rev = a.rev as i64;
    c.prepare_cached("INSERT INTO timeline_text (item_id, rev, text) VALUES (?1, ?2, ?3)")?
        .execute(params![a.id, rev, a.text])?;
    c.prepare_cached("UPDATE timeline_items SET rev=?2 WHERE id=?1")?
        .execute(params![a.id, rev])?;
    Ok(())
}

pub fn read(c: &Connection, item_id: &str) -> rusqlite::Result<String> {
    let mut s = c.prepare_cached("SELECT text FROM timeline_text WHERE item_id=?1 ORDER BY rev")?;
    let mut rows = s.query([item_id])?;
    let mut text = String::new();
    while let Some(row) = rows.next()? {
        text.push_str(row.get_ref(0)?.as_str()?);
    }
    Ok(text)
}

pub fn join(data: &mut Value, rest: &str) {
    if !rest.is_empty() {
        let first = data["text"].as_str().unwrap_or_default();
        data["text"] = json!(format!("{first}{rest}"));
    }
}

pub fn forget(c: &Connection, item_id: &str) -> anyhow::Result<()> {
    c.prepare_cached("DELETE FROM timeline_text WHERE item_id=?1")?
        .execute([item_id])?;
    Ok(())
}

pub fn delete_agent(c: &Connection, agent_id: &str) -> anyhow::Result<()> {
    c.execute(
        "DELETE FROM timeline_text WHERE item_id IN (SELECT id FROM timeline_items WHERE agent_id=?1)",
        [agent_id],
    )?;
    Ok(())
}

pub fn fold(c: &Connection) -> anyhow::Result<()> {
    let open: Vec<(String, String)> = c
        .prepare(
            "SELECT id, data FROM timeline_items WHERE id IN (SELECT item_id FROM timeline_text)",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (id, data) in open {
        let mut data = serde_json::from_str(&data)?;
        join(&mut data, &read(c, &id)?);
        c.execute(
            "UPDATE timeline_items SET data=?2 WHERE id=?1",
            params![id, data.to_string()],
        )?;
        forget(c, &id)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use paseo_core::Ctx;
    use paseo_core::config::Config;
    use paseo_core::db::Db;
    use paseo_protocol::types::{TimelineItem, TimelineKind};
    use serde_json::json;

    use super::*;
    use crate::store::{Page, init_schema, item, items, save_items};

    fn reply(id: &str, text: &str, done: bool) -> TimelineItem {
        TimelineItem {
            id: id.into(),
            agent_id: "a".into(),
            index: 0,
            kind: TimelineKind::AssistantMessage,
            data: json!({"text": text, "answer_to_steers": ["s"]}),
            done,
            created_at: 1,
            rev: Some(1),
        }
    }

    fn piece(rev: u64, text: &str) -> Append {
        Append {
            id: "r".into(),
            offset: 0,
            text: text.into(),
            rev,
        }
    }

    #[tokio::test]
    async fn an_open_reply_reads_whole_and_an_older_build_gets_it_whole() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
        init_schema(&ctx)?;
        let stored = || {
            ctx.db.with(|c| {
                Ok(c.query_row(
                    "SELECT data, (SELECT COUNT(*) FROM timeline_text) FROM timeline_items",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )?)
            })
        };
        ctx.db.with(|c| {
            save_items(c, &[reply("r", "one", false)])?;
            append(c, &piece(9, " two\0"))?;
            append(c, &piece(10, " 三"))
        })?;
        init_schema(&ctx)?;
        let whole = json!({"text": "one two\0 三", "answer_to_steers": ["s"]});
        for page in [
            Page::After(None, None),
            Page::SinceRev(9),
            Page::Before {
                before: None,
                limit: 5,
                probe: false,
            },
        ] {
            let rows = items(&ctx, "a", page).await?;
            assert_eq!((&rows[0].data, rows[0].rev), (&whole, Some(10)));
        }
        assert!(items(&ctx, "a", Page::SinceRev(10)).await?.is_empty());
        assert_eq!(
            item(&ctx, "a", "r").await?.map(|i| i.data),
            Some(whole.clone())
        );

        ctx.db.with(|c| fold(c))?;
        assert_eq!(stored()?, (whole.to_string(), 0));

        ctx.db.with(|c| {
            append(c, &piece(11, " four"))?;
            save_items(c, &[reply("r", "one two three four", true)])
        })?;
        assert_eq!(stored()?.1, 0, "a finished reply keeps no pieces");
        ctx.db.with(|c| append(c, &piece(12, "left by a crash")))?;
        init_schema(&ctx)?;
        assert_eq!(stored()?.1, 0);
        Ok(())
    }

    #[test]
    fn a_database_from_an_older_build_gets_the_new_search_triggers() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Db::open_in_memory()?;
        db.migrate(&[&crate::store::MIGRATIONS])?;
        let ctx = Ctx::with_db(Config::load(dir.path())?, db)?;
        let new_trigger = || {
            ctx.db.with(|c| {
                Ok(c.query_row(
                    "SELECT sql LIKE '%done%' FROM sqlite_master WHERE name='timeline_fts_update'",
                    [],
                    |r| r.get::<_, bool>(0),
                )?)
            })
        };
        assert!(!new_trigger()?);
        init_schema(&ctx)?;
        assert!(new_trigger()?);
        Ok(())
    }
}
