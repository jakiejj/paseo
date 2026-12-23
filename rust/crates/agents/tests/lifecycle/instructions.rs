//! Instructions and tools given to a new session.

use super::*;

/// Make `<home>/repo` a colocated jj repo and give the home a `jj` shim, as
/// `daemon run` does. `None` when jj is not installed.
fn jj_repo(home: &Path) -> anyhow::Result<Option<PathBuf>> {
    let repo = home.join("repo");
    let Ok(out) = std::process::Command::new("jj")
        .args(["git", "init", "--colocate"])
        .current_dir(&repo)
        .env("JJ_CONFIG", home.join("jj.toml"))
        .output()
    else {
        eprintln!("skipped: jj not installed");
        return Ok(None);
    };
    anyhow::ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::create_dir_all(home.join("shims"))?;
    std::fs::write(home.join("shims").join("jj"), "")?;
    Ok(Some(repo))
}

/// Prompt `id` with `text` and wait for the adapter to have `n` prompts.
async fn prompt_nth(e: &Env, id: &str, text: &str, n: usize) -> anyhow::Result<Vec<Vec<String>>> {
    e.call("agent.prompt", json!({"id": id, "text": text}))
        .await?;
    until("prompt reached the adapter", || {
        prompt_texts(&e.log()).len() >= n
    })
    .await?;
    e.wait(id).await?;
    Ok(prompt_texts(&e.log()))
}

fn agents_file(repo: &Path) -> Vec<String> {
    std::fs::read_to_string(repo.join(".jj").join("paseo-agents"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

#[tokio::test]
async fn deps_guidance_follows_host_selection_once_without_build_shims() -> anyhow::Result<()> {
    for (selection, enabled) in [
        (json!({"mode": "all"}), true),
        (json!({"mode": "custom", "skills": ["paseo-deps"]}), true),
        (json!({"mode": "custom", "skills": ["paseo-build"]}), false),
    ] {
        let e = env().await?;
        e.ctx
            .db
            .kv_set("skills.selection", selection.to_string())
            .await?;
        let a = e.create(Some("one")).await?;
        e.wait(&a.id).await?;
        let prompts = prompt_nth(&e, &a.id, "two", 2).await?;
        let guidance = &prompts[0][0];
        assert_eq!(guidance.contains("paseo-deps skill"), enabled);
        if enabled {
            assert!(guidance.contains("Rust") && guidance.contains("JavaScript"));
        }
        assert_eq!(prompts[0].last().expect("user prompt"), "one");
        assert_eq!(prompts[1], ["two"]);
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn build_pool_reaches_plain_workspaces_without_a_trigger_phrase() -> anyhow::Result<()> {
    let e = env().await?;
    let shims = e.dir.path().join("build-shims");
    std::fs::create_dir_all(&shims)?;
    std::fs::write(shims.join("paseo-build"), "")?;
    let a = e.create(Some("one")).await?;
    e.wait(&a.id).await?;
    let prompts = prompt_nth(&e, &a.id, "two", 2).await?;
    assert!(prompts[0][0].contains("paseo-build skill"));
    assert_eq!(prompts[1], vec!["two".to_string()]);
    let log = e.log();
    let launch = log
        .iter()
        .find(|m| m["method"] == "_env")
        .expect("adapter launch");
    let path = launch["params"]["jj"]["PATH"]
        .as_str()
        .expect("adapter PATH");
    assert_eq!(std::env::split_paths(path).next(), Some(shims));
    Ok(())
}

/// docs/jj.md "Agent integration": in a jj workspace the adapter starts with
/// the shims first on PATH and the shim env, the jj instructions go out once
/// per adapter connection, and `.jj/paseo-agents` lists the running agent.
#[tokio::test]
async fn jj_workspaces_get_the_shims_and_instructions_once_per_connection() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let Some(repo) = jj_repo(dir.path())? else {
        return Ok(());
    };
    let cfg = dir.path().join("config.toml");
    let toml = std::fs::read_to_string(&cfg)?;
    std::fs::write(
        &cfg,
        toml.replacen("[agents]\n", "[agents]\nidle_stop_secs = 1\n", 1),
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let jj_block = |t: &String| t.contains("kind=\"agent-instructions\"") && t.contains("Jujutsu");

    let a = e.create(Some("one")).await?;
    e.wait(&a.id).await?;
    assert_eq!(agents_file(&repo), vec![a.id.clone()]);
    let prompts = prompt_nth(&e, &a.id, "two", 2).await?;
    assert_eq!(prompts.len(), 2);
    assert!(jj_block(&prompts[0][0]), "{:?}", prompts[0]);
    assert!(prompts[0][0].contains("workspace_create"));
    assert!(prompts[0][0].contains("workspace_archive"));
    assert!(!prompts[0][0].contains("Another agent"));
    assert_eq!(prompts[1], vec!["two".to_string()]);

    let env = e
        .log()
        .into_iter()
        .find(|m| m["method"] == "_env")
        .map(|m| m["params"]["jj"].clone())
        .unwrap_or_default();
    assert_eq!(env["PASEO_JJ_AGENT"], json!(a.id));
    assert!(
        env["PASEO_JJ_REAL"]
            .as_str()
            .is_some_and(|p| p.ends_with("jj"))
    );
    let shims = e.dir.path().join("shims");
    let first = env["PATH"]
        .as_str()
        .and_then(|p| std::env::split_paths(p).next());
    assert_eq!(first, Some(shims));

    // The idle sweep stops the adapter; the next connection gets them again.
    until("idle adapter stopped and left", || {
        agents_file(&repo).is_empty()
    })
    .await?;
    let prompts = prompt_nth(&e, &a.id, "three", 3).await?;
    assert_eq!(prompts.len(), 3);
    assert!(jj_block(&prompts[2][0]), "{:?}", prompts[2]);
    Ok(())
}

/// Two agents in one working copy: `.jj/paseo-agents` lists both, and each
/// gets the shared addendum once while they share.
#[tokio::test]
async fn a_second_agent_in_the_working_copy_turns_on_shared_mode() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let Some(repo) = jj_repo(dir.path())? else {
        return Ok(());
    };
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let shared = |texts: &[String]| {
        texts
            .iter()
            .any(|t| t.contains("Other agent sessions share this directory"))
    };

    let a = e.create(Some("a1")).await?;
    e.wait(&a.id).await?;
    let b = e.create(Some("b1")).await?;
    until("b prompted", || prompt_texts(&e.log()).len() >= 2).await?;
    e.wait(&b.id).await?;
    let mut both = vec![a.id.clone(), b.id.clone()];
    both.sort();
    assert_eq!(agents_file(&repo), both);
    let prompts = prompt_texts(&e.log());
    assert!(!shared(&prompts[0]), "a alone: {:?}", prompts[0]);
    assert!(shared(&prompts[1]), "b shares: {:?}", prompts[1]);

    prompt_nth(&e, &a.id, "a2", 3).await?;
    let prompts = prompt_nth(&e, &a.id, "a3", 4).await?;
    assert!(shared(&prompts[2]), "a told once: {:?}", prompts[2]);
    assert_eq!(prompts[3], vec!["a3".to_string()]);

    e.call("agent.archive", json!({"id": b.id})).await?;
    until("b left", || agents_file(&repo) == vec![a.id.clone()]).await?;
    let prompts = prompt_nth(&e, &a.id, "a4", 5).await?;
    assert_eq!(prompts[4], vec!["a4".to_string()]);
    Ok(())
}
