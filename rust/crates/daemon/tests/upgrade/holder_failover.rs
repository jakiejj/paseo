//! Keep the destination fixed while replacing the daemon, then losing and
//! restoring the app's entry point. Only the client remembers the cursors.
use super::super::{holder_boot, holder_prompt, holder_upgrade, workspace};
use super::{Member, TIMEOUT, local, until_reaches};
use anyhow::{Context, ensure};
use paseo_core::client::{Client, ClientEvent, SubHandle};
use serde_json::{Value, json};
use std::time::Instant;
use tokio::process::Child;

async fn check_route(
    client: &Client,
    dest: &str,
    methods: &Value,
    agent: &Value,
) -> anyhow::Result<()> {
    until_reaches(client, dest).await?;
    let route = Some(dest.to_owned());
    let status = client
        .call("daemon.status", json!({}), route.clone())
        .await?;
    ensure!(
        status["host_id"] == dest,
        "wrong destination for {dest}: {status}"
    );
    let remote = client.call("rpc.list", Value::Null, route).await?;
    ensure!(remote == *methods, "capabilities changed at {dest}");
    ensure!(
        client.call("agent.get", agent.clone(), None).await.is_err(),
        "agent appeared on entry"
    );
    Ok(())
}

async fn read(out: &mut SubHandle, expected: &[u8]) -> anyhow::Result<u64> {
    let mut bytes = Vec::new();
    while bytes.len() < expected.len() {
        let Some(ClientEvent::Bytes(chunk)) = out.events.recv().await else {
            anyhow::bail!("output ended after {bytes:?}")
        };
        bytes.extend_from_slice(&chunk);
    }
    ensure!(
        bytes == expected,
        "wrong PTY bytes {bytes:?} vs {expected:?}"
    );
    Ok(out.first.seq.context("output cursor")? + bytes.len() as u64)
}

async fn resume(
    client: &Client,
    dest: &str,
    term: &Value,
    offset: u64,
    expected: &[u8],
) -> anyhow::Result<u64> {
    let mut out = client
        .subscribe(
            "terminal.output",
            term.clone(),
            Some(offset),
            Some(dest.into()),
        )
        .await?;
    ensure!(
        out.first.seq == Some(offset) && out.first.snapshot.is_none(),
        "lost offset {offset} on {dest}: {:?}",
        out.first.seq
    );
    read(&mut out, expected).await
}

async fn catch_up(
    client: &Client,
    dest: &str,
    id: &str,
    rows: &mut Vec<Value>,
) -> anyhow::Result<SubHandle> {
    let rev = rows
        .iter()
        .filter_map(|r| r["rev"].as_u64())
        .max()
        .unwrap_or(0);
    let sub = client
        .subscribe(
            "agent.timeline",
            json!({"id":id,"since_rev":rev}),
            None,
            Some(dest.into()),
        )
        .await?;
    for item in sub
        .first
        .snapshot
        .as_ref()
        .and_then(Value::as_array)
        .context("timeline snapshot")?
    {
        ensure!(
            item["agent_id"] == id && item["rev"].as_u64().is_some_and(|r| r > rev),
            "wrong item after {rev}: {item}"
        );
        let index = item["index"].as_u64().context("index")? as usize;
        if index == rows.len() {
            rows.push(item.clone());
        } else {
            let old = rows.get_mut(index).context("gap in history")?;
            ensure!(old["id"] == item["id"], "wrong ID on {dest} at {index}");
            *old = item.clone();
        }
    }
    Ok(sub)
}

pub(super) async fn run(
    fixture: &holder_prompt::Fixture,
    member: &mut Member,
    service: &mut Child,
    host: &Client,
    dest: &str,
    app: &Client,
    backup: &Client,
) -> anyhow::Result<()> {
    let home = &fixture.home;
    let id = &fixture.initial.id;
    let agent = json!({"id":id});
    let route = Some(dest.to_owned());
    let methods = host.call("rpc.list", Value::Null, None).await?;
    check_route(app, dest, &methods, &agent).await?;
    let pending = app
        .call("agent.permissions", agent.clone(), route.clone())
        .await?;
    let queue = app
        .call("agent.queue", agent.clone(), route.clone())
        .await?;
    ensure!(
        pending.as_array().is_some_and(|p| p.len() == 1)
            && queue[0]["text"] == "queued while blocked"
    );
    let mut rows = Vec::new();
    let _stream = catch_up(app, dest, id, &mut rows).await?;
    ensure!(!rows.is_empty());

    let restart = Instant::now();
    paseo_daemon::pidfile::stop(home, TIMEOUT).await?;
    service.wait().await?;
    *service = holder_upgrade::daemon(&home.join("bin/paseo"), home)?;
    let direct = local(home).await?;
    check_route(app, dest, &methods, &agent).await?;
    ensure!(
        app.call("agent.permissions", agent.clone(), route.clone())
            .await?
            == pending
    );
    ensure!(
        app.call("agent.queue", agent.clone(), route.clone())
            .await?
            == queue
    );
    let restarted = restart.elapsed();

    let ws = workspace(&direct, &home.join("repo")).await?;
    let created = app
        .call(
            "terminal.create",
            json!({"workspace_id":ws,"command":"sh","args":["-c","stty -echo; printf 'ready\\n'; exec cat"]}),
            route.clone(),
        )
        .await?;
    let term = json!({"id":created["id"]});
    let mut out = app
        .subscribe("terminal.output", term.clone(), None, route.clone())
        .await?;
    let offset = if out
        .first
        .snapshot
        .as_ref()
        .is_some_and(|s| s["replay"].as_str().is_some_and(|r| r.contains("ready")))
    {
        out.first.seq.context("initial offset")?
    } else {
        read(&mut out, b"ready\r\n").await?
    };
    let _stream = catch_up(app, dest, id, &mut rows).await?;
    let op = json!({"id":id,"text":"third routed","op":"third"});
    let accepted = app.call("agent.prompt", op.clone(), route.clone()).await?;
    ensure!(accepted["queued"] == true);
    let start = Instant::now();
    member.daemon.kill().await?;
    ensure!(
        out.events.recv().await.is_none(),
        "old entry still delivering"
    );
    direct
        .call(
            "terminal.input",
            json!({"id":term["id"],"data":"away\n"}),
            None,
        )
        .await?;
    let effects = home.join("permission-effects");
    std::fs::File::create_new(&effects)?;
    let answer = json!({"id":id,"request_id":pending[0]["request_id"],"option_id":"accept"});
    direct
        .call("agent.permission.respond", answer.clone(), None)
        .await?;
    while direct.call("agent.get", agent.clone(), None).await?["status"] != "idle"
        || direct.call("agent.queue", agent.clone(), None).await? != json!([])
    {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    check_route(backup, dest, &methods, &agent).await?;
    let _backup_stream = catch_up(backup, dest, id, &mut rows).await?;
    let away = resume(backup, dest, &term, offset, b"away\r\n").await?;
    let recovered = start.elapsed();
    ensure!(
        backup
            .call("agent.prompt", op.clone(), route.clone())
            .await?
            == accepted
    );
    ensure!(
        backup
            .call("agent.permission.respond", answer, route.clone())
            .await
            .expect_err("approval settled")
            .code
            == "not_found"
    );
    let resized = backup
        .call(
            "terminal.resize",
            json!({"id":term["id"], "cols":50, "rows":10}),
            route.clone(),
        )
        .await?;
    ensure!(resized["cols"] == 50 && resized["rows"] == 10);
    // App-generated SGR travels as ordinary terminal input. A newline
    // flushes the canonical PTY line so cat echoes those bytes verbatim.
    const MOUSE: &str = "\x1b[<0;1;1M\x1b[<32;1;1M\x1b[<0;1;1m";
    backup
        .call(
            "terminal.input",
            json!({"id":term["id"],"data":format!("{MOUSE}\n")}),
            route.clone(),
        )
        .await?;
    let start = Instant::now();
    member.daemon = Member::spawn(&member.home)?;
    local(&member.home).await?.shutdown().await;
    let restored = Client::connect(&member.url, &member.token).await?;
    check_route(&restored, dest, &methods, &agent).await?;
    let _restored_stream = catch_up(&restored, dest, id, &mut rows).await?;
    let back = resume(
        &restored,
        dest,
        &term,
        away,
        format!("{MOUSE}\r\n").as_bytes(),
    )
    .await?;
    let elapsed = start.elapsed();
    ensure!(restored.call("agent.prompt", op, route.clone()).await? == accepted);
    ensure!(
        restored
            .call("agent.permissions", agent.clone(), route.clone())
            .await?
            == json!([])
    );
    ensure!(
        restored
            .call("agent.queue", agent.clone(), route.clone())
            .await?
            == json!([])
    );
    let actual = direct.call("agent.timeline.get", agent, None).await?;
    let expected = actual.as_array().context("authoritative timeline")?;
    for i in 0..rows.len().max(expected.len()) {
        ensure!(
            rows.get(i) == expected.get(i),
            "destination {dest} first divergent row {i}: {:?} vs {:?}",
            rows.get(i),
            expected.get(i)
        );
    }
    let ends = super::super::turn_ends(&direct, id).await?;
    ensure!(ends == ["end_turn"; 3], "terminal states {ends:?}");
    let calls = holder_boot::provider_requests(home)?;
    let turns = holder_prompt::turn_texts(&calls);
    ensure!(
        turns.len() == 3
            && turns
                .iter()
                .zip(["needs permission", "queued while blocked", "third routed"])
                .all(|(turn, text)| turn.contains(text)),
        "unexpected dispatch {turns:?}"
    );
    ensure!(
        calls
            .iter()
            .filter(|c| c["result"]["decision"] == "accept")
            .count()
            == 1
    );
    ensure!(
        holder_boot::provider_pid(&fixture.store, &fixture.initial)? == fixture.initial_provider
    );
    ensure!(
        std::fs::read_to_string(effects)? == "accepted\n",
        "wrong number of approved effects at {dest}"
    );
    direct.call("terminal.kill", term, None).await?;
    println!(
        "destination {dest}: restart {restarted:?}, backup {recovered:?}, return {elapsed:?}, PTY {offset}/{away}/{back}, {} rows",
        rows.len()
    );
    Ok(())
}
