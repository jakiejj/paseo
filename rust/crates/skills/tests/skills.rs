//! skill.* methods over a real registry against temp skill roots.

use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::{Caller, Ctx};
use serde_json::{Value, json};

async fn setup(dir: &std::path::Path) -> anyhow::Result<Ctx> {
    let roots = [dir.join("claude"), dir.join("agents")];
    std::fs::create_dir_all(dir.join("src/extra"))?;
    std::fs::write(
        dir.join("src/extra/SKILL.md"),
        "---\nname: extra\ndescription: An extra skill\n---\nbody\n",
    )?;
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "[skills]\ntargets = [{:?}, {:?}]\nsource = {:?}\n",
            roots[0],
            roots[1],
            dir.join("src")
        ),
    )?;
    let ctx = Ctx::with_db(Config::load(dir)?, Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    paseo_skills::init(&ctx, &mut reg).await?;
    assert!(
        reg.scalar_results().is_empty(),
        "{:?}",
        reg.scalar_results()
    );
    ctx.install_registry(reg);
    Ok(ctx)
}

async fn call(ctx: &Ctx, method: &str, params: Value) -> anyhow::Result<Value> {
    Ok(ctx
        .call_local(Caller::client("t"), method, params, None, None)
        .await?)
}

fn state(status: &Value, name: &str) -> String {
    status["skills"]
        .as_array()
        .and_then(|a| a.iter().find(|s| s["name"] == name))
        .map(|s| s["state"].as_str().unwrap_or_default().to_string())
        .unwrap_or_default()
}

#[tokio::test]
async fn retired_skills_require_confirmation_even_when_selecting_all() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let d = dir.path();
    let ctx = setup(d).await?;
    let old = d.join("claude/paseo-loop");
    std::fs::create_dir_all(old.join("notes"))?;
    std::fs::write(old.join("SKILL.md"), "loop-v1")?;
    std::fs::write(old.join("notes/mine.md"), "keep until confirmed")?;
    let other = d.join("agents/paseo-epic");
    std::fs::create_dir_all(&other)?;
    std::fs::write(other.join(".paseo-rs-managed.json"), r#"{"files":{}}"#)?;
    let status = call(&ctx, "skill.list", json!({})).await?;
    assert_eq!(state(&status, "paseo"), "not_installed");
    assert!(
        status["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "paseo-loop" && s["retired"] == true && s["selected"] == false)
    );
    call(&ctx, "skill.select", json!({"mode":"all"})).await?;
    let service = ctx.services.get::<paseo_skills::Skills>().expect("service");
    service.apply(service.selection().await?).await?;
    assert!(old.join("notes/mine.md").exists());
    assert!(other.exists());
    let saved = call(
        &ctx,
        "skill.select",
        json!({"mode":"all", "confirmed_removals":["paseo-loop","paseo"]}),
    )
    .await?;
    assert!(!old.exists());
    assert!(other.exists());
    assert_eq!(state(&saved, "paseo"), "installed");
    assert_eq!(state(&saved, "paseo-loop"), "");
    assert_eq!(saved["selection"], json!({"mode":"all"}));
    Ok(())
}

#[tokio::test]
async fn select_installs_and_deselect_removes() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let d = dir.path();
    let ctx = setup(d).await?;

    let s = call(&ctx, "skill.list", json!({})).await?;
    assert!(s["selection"].is_null());
    assert_eq!(state(&s, "paseo"), "not_installed");
    assert_eq!(state(&s, "extra"), "not_installed");

    // A user's own skill with a bundled name is a conflict and stays untouched.
    std::fs::create_dir_all(d.join("agents/paseo-advisor"))?;
    std::fs::write(d.join("agents/paseo-advisor/SKILL.md"), "mine")?;

    let s = call(&ctx, "skill.select", json!({"mode": "all"})).await?;
    assert_eq!(state(&s, "paseo"), "installed");
    assert_eq!(state(&s, "paseo-build"), "installed");
    assert_eq!(state(&s, "paseo-deps"), "installed");
    assert_eq!(state(&s, "extra"), "installed");
    assert_eq!(state(&s, "paseo-advisor"), "conflict");
    assert_eq!(s["errors"].as_array().map(Vec::len), Some(1));
    assert!(d.join("claude/paseo/SKILL.md").exists());
    assert!(d.join("claude/paseo-advisor/SKILL.md").exists());
    assert_eq!(
        std::fs::read_to_string(d.join("agents/paseo-advisor/SKILL.md"))?,
        "mine"
    );

    let s = call(
        &ctx,
        "skill.select",
        json!({"mode": "custom", "skills": ["extra", " paseo "]}),
    )
    .await?;
    assert_eq!(
        s["selection"],
        json!({"mode": "custom", "skills": ["extra", "paseo"]})
    );
    assert_eq!(state(&s, "paseo-handoff"), "not_installed");
    assert!(!d.join("claude/paseo-handoff").exists());
    assert!(d.join("agents/extra/SKILL.md").exists());

    let err = call(
        &ctx,
        "skill.select",
        json!({"mode": "custom", "skills": ["nope"]}),
    )
    .await;
    assert!(err.is_err());

    // Editing the source makes it outdated; a restart's apply brings it back.
    std::fs::write(
        d.join("src/extra/SKILL.md"),
        "---\nname: extra\ndescription: v2\n---\n",
    )?;
    let s = call(&ctx, "skill.list", json!({})).await?;
    assert_eq!(state(&s, "extra"), "outdated");
    let skills = ctx.services.get::<paseo_skills::Skills>().expect("service");
    skills.apply(skills.selection().await?).await?;
    assert_eq!(
        state(&skills.status(vec![]).await?.to_json(), "extra"),
        "installed"
    );

    let s = call(&ctx, "skill.uninstall", json!({})).await?;
    assert!(s["selection"].is_null());
    assert_eq!(state(&s, "paseo"), "not_installed");
    assert!(!d.join("claude/paseo").exists());
    assert!(!d.join("agents/extra").exists());
    assert_eq!(
        std::fs::read_to_string(d.join("agents/paseo-advisor/SKILL.md"))?,
        "mine"
    );
    Ok(())
}

trait ToJson {
    fn to_json(&self) -> Value;
}

impl<T: serde::Serialize> ToJson for T {
    fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_default()
    }
}

fn git(dir: &std::path::Path, args: &[&str]) -> anyhow::Result<()> {
    let st = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .status()?;
    anyhow::ensure!(st.success(), "git {args:?}");
    Ok(())
}

#[tokio::test]
async fn add_clones_a_skill_from_git() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let d = dir.path();
    let ctx = setup(d).await?;

    // A repo with a skill at its root and another in a subdirectory.
    let repo = d.join("remote/my-skill");
    std::fs::create_dir_all(repo.join("more/sub-skill"))?;
    std::fs::write(
        repo.join("SKILL.md"),
        "---\nname: my-skill\ndescription: From git\n---\n",
    )?;
    std::fs::write(
        repo.join("more/sub-skill/SKILL.md"),
        "---\nname: sub-skill\ndescription: Nested\n---\n",
    )?;
    git(&repo, &["init", "-q"])?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "-qm", "skills"])?;
    let url = format!("file://{}", repo.display());

    call(&ctx, "skill.select", json!({"mode": "all"})).await?;
    let s = call(&ctx, "skill.add", json!({"url": url})).await?;
    assert_eq!(state(&s, "my-skill"), "installed");
    assert!(d.join("src/my-skill/SKILL.md").exists());
    // The clone's .git is never installed.
    assert!(d.join("claude/my-skill/SKILL.md").exists());
    assert!(!d.join("claude/my-skill/.git").exists());

    let s = call(
        &ctx,
        "skill.add",
        json!({"url": url, "path": "more/sub-skill"}),
    )
    .await?;
    assert_eq!(state(&s, "sub-skill"), "installed");
    // No leftover clone directory.
    let names: Vec<String> = std::fs::read_dir(d.join("src"))?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().all(|n| !n.starts_with('.')), "{names:?}");

    for bad in [
        json!({"url": url}),                                 // already there
        json!({"url": url, "path": "../x", "name": "x"}),    // escapes
        json!({"url": url, "path": "more", "name": "none"}), // no SKILL.md
        json!({"url": "file:///nonexistent/repo", "name": "gone"}),
        json!({"url": "--upload-pack=x"}),
    ] {
        assert!(call(&ctx, "skill.add", bad.clone()).await.is_err(), "{bad}");
    }
    assert!(!d.join("src/none").exists() && !d.join("src/gone").exists());
    Ok(())
}

#[tokio::test]
async fn add_keeps_url_credentials_out_of_the_clone() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let d = dir.path();
    let ctx = setup(d).await?;
    let repo = d.join("remote/cred-skill");
    std::fs::create_dir_all(&repo)?;
    std::fs::write(
        repo.join("SKILL.md"),
        "---\nname: cred-skill\ndescription: From git\n---\n",
    )?;
    git(&repo, &["init", "-q"])?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "-qm", "skill"])?;
    // git accepts and ignores userinfo on a file://localhost URL.
    let url = format!("file://bob:s3cret-token@localhost{}", repo.display());

    call(&ctx, "skill.add", json!({ "url": url })).await?;
    let clone = d.join("src/cred-skill");
    let config = std::fs::read_to_string(clone.join(".git/config"))?;
    assert!(!config.contains("s3cret"), "{config}");
    assert!(
        config.contains(&format!("file://localhost{}", repo.display())),
        "{config}"
    );
    Ok(())
}

#[tokio::test]
async fn add_errors_never_echo_url_credentials() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let ctx = setup(dir.path()).await?;
    // Port 1 refuses: git fails and its stderr names the URL. No host path:
    // the derived name is invalid and the error names it.
    for url in [
        "https://bob:s3cret-token@127.0.0.1:1/o/leak.git",
        "https://bob:s3cret-token@github.com",
    ] {
        let err = call(&ctx, "skill.add", json!({ "url": url }))
            .await
            .expect_err(url)
            .to_string();
        assert!(!err.contains("s3cret"), "{err}");
    }
    Ok(())
}
