use std::path::Path;

use anyhow::Context;
use paseo_core::{Ctx, config::Config, db::Db};
use rusqlite::Connection;
use serde_json::json;

use super::{MIGRATIONS, Page, agent_by_op, init_schema, items, load_agent, positions, prompt_op};

const COPIED_TABLES: &[&str] = &[
    "agents",
    "timeline_items",
    "prompt_ops",
    "timeline_retirements",
    "external_sessions",
    "agent_seeds",
];

const EXCLUDED_TABLES: &[&str] = &[
    "agent_processes",
    "provider_profiles",
    "provider_cache",
    "npx_bins",
    "agent_commands",
];

const QUEUE: &str = r#"[
    {"id":"prm_first","created_at":11,"p":{"text":"first","images":[],"sender":"owner","source":null}},
    {"id":"prm_second","created_at":12,"p":{"text":"second","images":[],"sender":"worker","source":{"host":"host_a","agent_id":"agt_worker","title":null}}}
]"#;

fn attach_legacy(c: &Connection, path: &Path) -> anyhow::Result<()> {
    let uri_path = path
        .to_str()
        .context("fixture database path must be UTF-8")?
        .replace('%', "%25")
        .replace('?', "%3F")
        .replace('#', "%23");
    c.execute(
        "ATTACH DATABASE ?1 AS legacy",
        [format!("file:{uri_path}?mode=ro")],
    )?;
    Ok(())
}

// The fixture initializes both stores with the same schema. The daemon has
// already drained and closed the source before opening this connection.
fn copy_drained_fixture(source: &Path, target: &Db) -> anyhow::Result<()> {
    target.with(|c| {
        c.execute_batch("PRAGMA main.synchronous=FULL;")?;
        attach_legacy(c, source)?;
        let result = c.transaction().and_then(|tx| {
            for table in COPIED_TABLES {
                tx.execute_batch(&format!(
                    "INSERT INTO main.{table} SELECT * FROM legacy.{table};"
                ))?;
            }
            // Agent deletion can leave the retirement sequence above all surviving IDs.
            tx.execute_batch(
                "DELETE FROM main.sqlite_sequence WHERE name='timeline_retirements';
                 INSERT INTO main.sqlite_sequence SELECT * FROM legacy.sqlite_sequence
                 WHERE name='timeline_retirements';",
            )?;
            tx.commit()
        });
        let detach = c.execute_batch("DETACH DATABASE legacy;");
        result?;
        detach?;
        Ok(())
    })
}

fn seed_fixture(db: &Db) -> anyhow::Result<()> {
    db.migrate(&[&MIGRATIONS])?;
    db.with(|c| {
        c.execute_batch(
            r#"
            INSERT INTO agents (id, workspace_id, status, archived, auto_title, json,
                options, config_options, create_op, created_at, system_prompt)
                VALUES ('agt_fixture', 'wks_fixture', 'idle', 0, 1,
                    '{"id":"agt_fixture","workspace_id":"wks_fixture","status":"idle","archived":false,
                      "title":"Fixture","provider":"codex","session_id":"sess_fixture","created_at":1,"updated_at":2}',
                    '{"mode":"review"}', '[{"id":"mode"}]', 'create_fixture', 1, 'Use fixture inputs');
            INSERT INTO timeline_retirements
                (id, agent_id, after_rev, item_ids, created_at, prior_session_id, native, child_ids)
                VALUES (7, 'agt_fixture', 11, '["itm_retired"]', 20, 'sess_prior', 1, '["agt_child"]');
            UPDATE sqlite_sequence SET seq=10 WHERE name='timeline_retirements';
            INSERT INTO timeline_items VALUES
                ('itm_visible', 'agt_fixture', 4, 'user_message', '{"text":"Searchable visible text"}', 1, 4, 11, NULL),
                ('itm_retired', 'agt_fixture', 5, 'assistant_message', '{"text":"Searchable retired text"}', 1, 5, 14, 7);
            INSERT INTO prompt_ops VALUES
                ('agt_fixture', 'op_first', '{"prompt":"prm_first","queued":true,"position":1}', 11),
                ('agt_fixture', 'op_second', '{"prompt":"prm_second","queued":true,"position":2}', 12);
            INSERT INTO external_sessions VALUES ('agt_fixture', '/fixture/transcript.jsonl', 146);
            INSERT INTO agent_seeds VALUES ('agt_fixture', 'paseo://agent/agt_prior/transcript?rev=11', 'Fixture seed', 10);
            INSERT INTO agent_processes VALUES (42, 42, 'agt_fixture', '1', 'fixture', 1);
            INSERT INTO provider_profiles VALUES ('codex', 'fixture', '{}', 1);
            INSERT INTO provider_cache VALUES ('codex', '{}');
            INSERT INTO npx_bins VALUES ('fixture', '{}');
            INSERT INTO agent_commands VALUES ('agt_fixture', 'codex', '/fixture', '[]', 1);
            INSERT INTO kv VALUES ('fixture.host_setting', 'host-owned');
            DELETE FROM timeline_fts;
            "#,
        )?;
        c.execute("UPDATE agents SET prompt_queue=?1", [QUEUE])?;
        Ok(())
    })
}

#[tokio::test]
async fn drained_copy_reopens_with_exact_queue_retry_records_and_timeline_cursor()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let source_path = dir.path().join("legacy.db");
    let target_path = dir.path().join("holder.db");
    seed_fixture(&Db::open(&source_path)?)?;
    let target = Db::open(&target_path)?;
    target.migrate(&[&MIGRATIONS])?;
    copy_drained_fixture(&source_path, &target)?;
    drop(target);

    Db::check_readable(&target_path, &[&MIGRATIONS])?;
    let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open(&target_path)?)?;
    init_schema(&ctx)?;
    let agent = agent_by_op(&ctx, "create_fixture")
        .await?
        .context("copied create operation was missing")?;
    assert_eq!(agent.session_id.as_deref(), Some("sess_fixture"));
    let loaded = load_agent(&ctx, &agent.id)
        .await?
        .context("copied agent was missing")?;
    assert_eq!(loaded.prompt_queue, QUEUE);
    for (op, prompt, position) in [("op_first", "prm_first", 1), ("op_second", "prm_second", 2)] {
        assert_eq!(
            prompt_op(&ctx, &agent.id, op).await?,
            Some(json!({"prompt": prompt, "queued": true, "position": position})),
        );
    }
    assert_eq!(positions(&ctx, &agent.id).await?, (6, 14));
    let visible = items(&ctx, &agent.id, Page::SinceRev(10)).await?;
    assert_eq!(visible.len(), 1);
    assert_eq!(
        (visible[0].id.as_str(), visible[0].index, visible[0].rev),
        ("itm_visible", 4, Some(11))
    );
    assert!(items(&ctx, &agent.id, Page::SinceRev(11)).await?.is_empty());
    let hits = crate::search::search(&ctx, "Searchable", None, None, 10).await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].item_id, "itm_visible");

    ctx.db.with(|c| {
        let integrity: String = c.pragma_query_value(None, "integrity_check", |r| r.get(0))?;
        assert_eq!(integrity, "ok");
        attach_legacy(c, &source_path)?;
        for table in COPIED_TABLES {
            for (left, right) in [("main", "legacy"), ("legacy", "main")] {
                let different: bool = c.query_row(
                    &format!("SELECT EXISTS (SELECT * FROM {left}.{table} EXCEPT SELECT * FROM {right}.{table})"),
                    [],
                    |r| r.get(0),
                )?;
                assert!(!different, "{left}.{table} differs from {right}.{table}");
            }
        }
        for table in EXCLUDED_TABLES {
            let rows: i64 = c.query_row(&format!("SELECT count(*) FROM main.{table}"), [], |r| r.get(0))?;
            assert_eq!(rows, 0, "unexpected rows in target {table}");
        }
        let sequence: i64 = c.query_row("SELECT seq FROM main.sqlite_sequence WHERE name='timeline_retirements'", [], |r| r.get(0))?;
        assert_eq!(sequence, 10);
        let source_index_rows: i64 = c.query_row("SELECT count(*) FROM legacy.timeline_fts", [], |r| r.get(0))?;
        assert_eq!(source_index_rows, 0);
        Ok(())
    })?;
    assert_eq!(ctx.db.kv_get_now("fixture.host_setting")?, None);
    Ok(())
}
