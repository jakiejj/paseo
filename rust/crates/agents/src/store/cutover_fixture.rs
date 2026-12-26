use anyhow::Context;
use paseo_core::{Ctx, config::Config, db::Db};
use serde_json::json;

use super::cutover::{COPIED_TABLES, EXCLUDED_TABLES, attach_legacy, copy_store};
use super::{
    MIGRATIONS, Page, agent_by_op, first_user_message, init_schema, items, load_agent,
    open_items_closed, positions, prompt_op,
};

const QUEUE: &str = r#"[
    {"id":"prm_first","created_at":11,"p":{"text":"first","images":[],"sender":"owner","source":null}},
    {"id":"prm_second","created_at":12,"p":{"text":"second","images":[],"sender":"worker","source":{"host":"host_a","agent_id":"agt_worker","title":null}}}
]"#;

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
            INSERT INTO agents (id, workspace_id, status, archived, auto_title, json,
                options, config_options, create_op, created_at, system_prompt)
                VALUES ('agt_claude', 'wks_fixture', 'idle', 0, 0,
                    '{"id":"agt_claude","workspace_id":"wks_fixture","status":"idle","archived":false,
                      "title":"Claude Fixture","provider":"claude","session_id":"sess_claude",
                      "mode":"default","created_at":1,"updated_at":3}',
                    '{"thought_level":"high"}', '[]', 'create_claude', 1, 'Use Claude fixture inputs');
            INSERT INTO timeline_items VALUES
                ('itm_claude_permission', 'agt_claude', 0, 'permission', '{"request_id":"req_claude","title":"Fixture permission","options":[{"id":"allow_once","kind":"allow_once","name":"Allow once"}],"answer":"allow_once","answered_by":"fixture-owner"}', 1, 3, 3, NULL);
            INSERT INTO external_sessions VALUES ('agt_claude', '/fixture/claude.jsonl', 200);
            INSERT INTO provider_profiles VALUES ('claude', 'claude-fixture', '{"provider":"claude","name":"claude-fixture","mode":"default"}', 1);
            INSERT INTO agent_processes VALUES (43, 43, 'agt_claude', '1', 'fixture', 1);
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
            INSERT INTO kv VALUES ('agents.idle_cleanup', '{"generation":1,"values":{"enabled":false}}');
            DELETE FROM timeline_fts;
            "#,
        )?;
        c.execute("UPDATE agents SET prompt_queue=?1 WHERE id='agt_fixture'", [QUEUE])?;
        Ok(())
    })
}

#[tokio::test]
async fn finding_a_few_items_does_not_decode_the_rest_of_the_history() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Db::open(&dir.path().join("paseo.db"))?;
    db.migrate(&[&MIGRATIONS])?;
    db.with(|c| {
        Ok(c.execute_batch(
            r#"
            INSERT INTO agents (id, workspace_id, status, archived, auto_title, json, created_at)
                VALUES ('agt_long', 'wks_fixture', 'idle', 0, 1, '{}', 1);
            INSERT INTO timeline_items VALUES
                ('itm_other', 'agt_long', 0, 'kind_from_a_newer_host', '{}', 1, 1, 1, NULL),
                ('itm_gone', 'agt_long', 1, 'user_message', '{"text":"rewound"}', 0, 2, 2, 7),
                ('itm_first', 'agt_long', 2, 'user_message', '{"text":"first"}', 1, 3, 3, NULL),
                ('itm_second', 'agt_long', 3, 'user_message', '{"text":"second"}', 1, 4, 4, NULL),
                ('itm_open', 'agt_long', 4, 'permission', '{"request_id":"r","answer":null}', 0, 5, 5, NULL);
            "#,
        )?)
    })?;
    let ctx = Ctx::with_db(Config::load(dir.path())?, db)?;

    let first = first_user_message(&ctx, "agt_long").await?;
    assert_eq!(first.map(|i| i.id).as_deref(), Some("itm_first"));
    let closed = open_items_closed(&ctx, "agt_long").await?;
    assert_eq!(closed.len(), 1);
    assert_eq!((closed[0].id.as_str(), closed[0].done), ("itm_open", true));
    assert_eq!(closed[0].data["answer"], "cancelled");
    assert!(
        items(&ctx, "agt_long", Page::After(None, None))
            .await
            .is_err()
    );
    Ok(())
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
    copy_store(&source_path, &target)?;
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
    let claude = agent_by_op(&ctx, "create_claude")
        .await?
        .context("copied Claude agent was missing")?;
    assert_eq!(claude.provider, "claude");
    assert_eq!(claude.session_id.as_deref(), Some("sess_claude"));
    assert_eq!(claude.mode.as_deref(), Some("default"));
    let permissions = items(&ctx, &claude.id, Page::SinceRev(0)).await?;
    assert_eq!(permissions.len(), 1);
    assert_eq!(
        permissions[0].kind,
        paseo_protocol::types::TimelineKind::Permission
    );
    assert_eq!(permissions[0].data["answer"], "allow_once");
    assert_eq!(permissions[0].data["answered_by"], "fixture-owner");
    assert!(
        crate::profiles::get(&ctx, "claude", "claude-fixture")
            .await?
            .is_none()
    );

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
        assert_eq!(
            c.query_row(
                "SELECT json_extract(json, '$.mode') FROM legacy.provider_profiles WHERE provider='claude' AND name='claude-fixture'",
                [],
                |r| r.get::<_, String>(0),
            )?,
            "default"
        );
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM legacy.agent_processes", [], |r| r.get::<_, i64>(0))?,
            2
        );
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
    assert!(!crate::idle_cleanup::load(&ctx).await?.enabled);
    Ok(())
}
