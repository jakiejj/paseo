//! paseo-jj against a real `jj` (0.48+ on PATH) in temp repos.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use paseo_jj::{DiffRange, FileStatus, Jj, Tools, Workspace};

/// A temp dir holding a colocated repo `repo/` (the `default` workspace).
struct Repo {
    _dir: tempfile::TempDir,
    jj: Jj,
    root: PathBuf,
}

impl Repo {
    async fn new() -> Result<Repo> {
        let jj = Tools::detect_from_env(None).await.jj()?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("repo");
        let r = Repo {
            _dir: dir,
            jj,
            root,
        };
        r.cli(
            r.root.parent().context("no parent")?,
            &["git", "init", "--colocate", "repo"],
        )?;
        r.cli(
            &r.root,
            &["config", "set", "--repo", "user.name", "Test User"],
        )?;
        r.cli(
            &r.root,
            &["config", "set", "--repo", "user.email", "test@example.com"],
        )?;
        // `git init` already gave `@` the author from the user's own config.
        r.cli(&r.root, &["metaedit", "--update-author"])?;
        Ok(r)
    }

    fn ws(&self) -> Workspace {
        Workspace::new(self.jj.clone(), &self.root, "default")
    }

    /// Plain jj, as a user in a terminal would run it (it snapshots).
    fn cli(&self, cwd: &Path, args: &[&str]) -> Result<String> {
        let out = Command::new(self.jj.bin())
            .args(["--no-pager", "--color", "never"])
            .args(args)
            .current_dir(cwd)
            .output()?;
        if !out.status.success() {
            bail!("jj {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn write(&self, rel: &str, content: &[u8]) -> Result<()> {
        let p = self.root.join(rel);
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(p, content)?;
        Ok(())
    }
}

async fn op_head(ws: &Workspace) -> Result<String> {
    let ops = ws.op_log(1).await?;
    Ok(ops.first().context("no operations")?.id.clone())
}

#[tokio::test]
async fn reads_never_snapshot_or_create_an_operation() -> Result<()> {
    let r = Repo::new().await?;
    r.write("a.txt", b"one\n")?;
    r.cli(&r.root, &["commit", "-m", "base"])?;
    let ws = r.ws();
    let before = op_head(&ws).await?;

    r.write("new.txt", b"not yet recorded\n")?;
    ws.log("all()", 50, true).await?;
    ws.bookmarks().await?;
    ws.op_log(10).await?;
    let diff = ws.diff(DiffRange::Revisions("@"), &[]).await?;

    assert_eq!(op_head(&ws).await?, before, "reads made an operation");
    assert!(diff.is_empty(), "a read snapshotted new.txt: {diff:?}");

    // A snapshot records it, as the daemon.
    ws.snapshot().await?;
    let op = ws.op_log(1).await?.remove(0);
    assert_ne!(op.id, before);
    assert!(op.is_snapshot);
    assert_eq!(op.username, "paseo");
    assert_eq!(op.workspace_name, "default");
    let diff = ws.diff(DiffRange::Revisions("@"), &[]).await?;
    let paths: Vec<&str> = diff.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["new.txt"]);

    // Nothing changed: no new operation.
    ws.snapshot().await?;
    assert_eq!(op_head(&ws).await?, op.id);
    Ok(())
}

/// docs/jj.md, "Reads, writes and the working-copy lock": two loops of
/// `jj commit -m ... <own file>` in one workspace. Unlocked, this diverged
/// 24 changes in 30; under the lock it must make clean commits only.
#[tokio::test]
async fn locked_writers_in_one_workspace_never_diverge() -> Result<()> {
    const EACH: usize = 10;
    let r = Repo::new().await?;
    let ws = r.ws();
    let writer = |who: &'static str| {
        let ws = ws.clone();
        let root = r.root.clone();
        tokio::spawn(async move {
            for i in 0..EACH {
                let path = format!("{who}{i}.txt");
                std::fs::write(root.join(&path), format!("{who} {i}\n"))?;
                ws.write()
                    .run(&["commit", "-m", &format!("{who} {i}"), &path])
                    .await?;
            }
            anyhow::Ok(())
        })
    };
    let (a, b) = tokio::join!(writer("a"), writer("b"));
    a??;
    b??;

    let divergent = ws.log("divergent()", 100, false).await?;
    assert!(
        divergent.is_empty(),
        "{} divergent commits",
        divergent.len()
    );
    let commits = ws.log("::@- ~ root()", 100, false).await?;
    assert_eq!(commits.len(), 2 * EACH);
    for c in &commits {
        let files = ws.diff(DiffRange::Revisions(&c.commit_id), &[]).await?;
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        let (who, i) = c
            .description
            .trim_end()
            .split_once(' ')
            .context("description")?;
        assert_eq!(paths, [format!("{who}{i}.txt")], "{}", c.description);
    }
    // Every file is in some commit; nothing was left in @.
    assert!(ws.log("@", 1, false).await?[0].empty);
    Ok(())
}

#[tokio::test]
async fn log_reads_changes_bookmarks_working_copies_and_conflicts() -> Result<()> {
    let r = Repo::new().await?;
    r.write("a.txt", b"l1\nl2\nl3\n")?;
    r.cli(&r.root, &["commit", "-m", "base"])?;
    r.cli(&r.root, &["bookmark", "create", "main", "-r", "@-"])?;
    let ws = r.ws();

    // One workspace: jj lists no working copies, the current one is added.
    let at = ws.log("@", 1, false).await?.remove(0);
    assert_eq!(at.working_copies, ["default"]);
    assert!(at.empty && at.description.is_empty());
    let base = ws.log("@-", 1, true).await?.remove(0);
    assert_eq!(base.description, "base\n");
    assert_eq!(base.bookmarks, ["main"]);
    assert_eq!(base.author.name, "Test User");
    assert_eq!(base.author.email, "test@example.com");
    assert_eq!(at.parents, std::slice::from_ref(&base.change_id));
    assert!(base.change_id.starts_with(&base.short_change_id));
    assert!(!base.immutable && !base.conflict && !base.divergent);
    let stats = base.stats.context("stats")?;
    assert_eq!((stats.files, stats.additions, stats.deletions), (1, 3, 0));
    assert!(at.stats.is_none());

    // A second workspace shows up by name on its own @.
    let second = r.root.parent().context("parent")?.join("second");
    r.cli(
        &r.root,
        &[
            "workspace",
            "add",
            "--no-colocate",
            "--name",
            "paseo-second",
            "-r",
            "main",
            second.to_str().context("utf8")?,
        ],
    )?;
    let theirs = ws.log("paseo-second@", 1, false).await?.remove(0);
    assert_eq!(theirs.working_copies, ["paseo-second"]);
    let ours = ws.log("@", 1, false).await?.remove(0);
    assert_eq!(ours.working_copies, ["default"]);

    // Two sides edit one line: the merge is conflicted.
    r.cli(&r.root, &["new", "main", "-m", "left"])?;
    r.write("a.txt", b"l1\nLEFT\nl3\n")?;
    r.cli(&r.root, &["new", "main", "-m", "right"])?;
    r.write("a.txt", b"l1\nRIGHT\nl3\n")?;
    r.cli(
        &r.root,
        &["new", "description(exact:\"left\\n\")", "@", "-m", "merge"],
    )?;
    let merge = ws.log("@", 1, false).await?.remove(0);
    assert!(merge.conflict);
    assert_eq!(merge.conflicted_paths, ["a.txt"]);
    assert_eq!(merge.parents.len(), 2);

    // jj's revset errors are the caller's mistake.
    let err = ws
        .log("nope(", 1, false)
        .await
        .err()
        .context("bad revset")?;
    assert_eq!(err.code, "bad_request", "{err:?}");
    let err = ws
        .log("no_such_bookmark", 1, false)
        .await
        .err()
        .context("unknown")?;
    assert_eq!(err.code, "bad_request", "{err:?}");
    Ok(())
}

#[tokio::test]
async fn bookmarks_list_remotes_without_the_git_pseudo_remote() -> Result<()> {
    let r = Repo::new().await?;
    r.write("a.txt", b"a\n")?;
    r.cli(&r.root, &["commit", "-m", "base"])?;
    r.cli(&r.root, &["bookmark", "create", "main", "-r", "@-"])?;
    let remote = r.root.parent().context("parent")?.join("remote.git");
    let st = Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(&remote)
        .status()?;
    assert!(st.success());
    r.cli(
        &r.root,
        &[
            "git",
            "remote",
            "add",
            "origin",
            remote.to_str().context("utf8")?,
        ],
    )?;
    r.cli(&r.root, &["git", "push", "-b", "main"])?;
    r.cli(&r.root, &["bookmark", "create", "local-only", "-r", "@"])?;

    let ws = r.ws();
    let base = ws.log("main", 1, false).await?.remove(0);
    let at = ws.log("@", 1, false).await?.remove(0);
    let b = ws.bookmarks().await?;
    let names: Vec<&str> = b.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["local-only", "main"]);
    assert_eq!(b[0].change_id.as_deref(), Some(at.change_id.as_str()));
    assert!(b[0].remotes.is_empty());
    assert_eq!(b[1].change_id.as_deref(), Some(base.change_id.as_str()));
    assert_eq!(b[1].commit_id.as_deref(), Some(base.commit_id.as_str()));
    assert_eq!(b[1].remotes.len(), 1);
    let origin = &b[1].remotes[0];
    assert_eq!(origin.remote, "origin");
    assert!(origin.tracked && origin.synced);
    assert_eq!(origin.change_id.as_deref(), Some(base.change_id.as_str()));

    // Moved locally: no longer synced with origin.
    r.cli(&r.root, &["bookmark", "set", "main", "-r", "@"])?;
    let b = ws.bookmarks().await?;
    let main = b.iter().find(|b| b.name == "main").context("main")?;
    assert_eq!(main.change_id.as_deref(), Some(at.change_id.as_str()));
    assert!(!main.remotes[0].synced);
    assert_eq!(
        main.remotes[0].change_id.as_deref(),
        Some(base.change_id.as_str())
    );
    Ok(())
}

#[tokio::test]
async fn diff_lists_files_with_counts_patches_renames_and_conflicts() -> Result<()> {
    let r = Repo::new().await?;
    r.write("a.txt", b"l1\nl2\nl3\n")?;
    r.write("old.txt", b"keep\n")?;
    r.write("gone.txt", b"bye\n")?;
    r.write("bin.dat", b"\x00\x01\x02")?;
    r.cli(&r.root, &["commit", "-m", "base"])?;
    std::fs::rename(r.root.join("old.txt"), r.root.join("new.txt"))?;
    std::fs::remove_file(r.root.join("gone.txt"))?;
    r.write("a.txt", b"l1\nL2\nl3\nl4\n")?;
    r.write("bin.dat", b"\x00\x03")?;
    r.write("dir/sp ace.txt", b"x\n")?;
    let ws = r.ws();
    ws.snapshot().await?;

    let files = ws.diff(DiffRange::Revisions("@"), &[]).await?;
    type Row<'a> = (&'a str, Option<&'a str>, FileStatus, bool, u32, u32);
    let got: Vec<Row> = files
        .iter()
        .map(|f| {
            (
                f.path.as_str(),
                f.old_path.as_deref(),
                f.status,
                f.binary,
                f.additions,
                f.deletions,
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("a.txt", None, FileStatus::Modified, false, 2, 1),
            ("bin.dat", None, FileStatus::Modified, true, 0, 0),
            ("dir/sp ace.txt", None, FileStatus::Added, false, 1, 0),
            ("gone.txt", None, FileStatus::Deleted, false, 0, 1),
            ("new.txt", Some("old.txt"), FileStatus::Renamed, false, 0, 0),
        ]
    );
    assert!(files[0].patch.starts_with("diff --git a/a.txt b/a.txt\n"));
    assert!(files[0].patch.contains("\n-l2\n+L2\n"));
    assert!(files.iter().all(|f| !f.truncated && !f.conflicted));

    // Paths are literal, spaces and all.
    let only = ws
        .diff(DiffRange::Revisions("@"), &["dir/sp ace.txt"])
        .await?;
    assert_eq!(only.len(), 1);
    assert_eq!(only[0].path, "dir/sp ace.txt");
    let dir = ws.diff(DiffRange::Revisions("@"), &["dir"]).await?;
    assert_eq!(dir.len(), 1);

    // A conflicted file is marked, and its patch carries jj's markers.
    r.cli(&r.root, &["bookmark", "create", "main", "-r", "@-"])?;
    r.cli(&r.root, &["new", "main", "-m", "left"])?;
    r.write("a.txt", b"l1\nLEFT\nl3\n")?;
    r.cli(&r.root, &["new", "main", "-m", "right"])?;
    r.write("a.txt", b"l1\nRIGHT\nl3\n")?;
    r.cli(
        &r.root,
        &["new", "description(exact:\"left\\n\")", "@", "-m", "merge"],
    )?;
    let files = ws
        .diff(
            DiffRange::FromTo {
                from: "main",
                to: "@",
            },
            &[],
        )
        .await?;
    assert_eq!(files.len(), 1);
    assert!(files[0].conflicted);
    assert!(
        files[0].patch.contains("+<<<<<<< conflict 1 of 1"),
        "{}",
        files[0].patch
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn the_version_gate_refuses_a_missing_or_old_jj() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let bin = tempfile::tempdir()?;
    let fake = bin.path().join("jj");
    std::fs::write(&fake, "#!/bin/sh\necho 'jj 0.47.2-deadbeef'\n")?;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))?;

    let old = Tools::detect(Some(bin.path().as_os_str()), None).await;
    assert!(!old.jj_supported());
    let err = old.jj().err().context("old jj passed the gate")?;
    assert_eq!(err.code, "failed_precondition");
    let data = err.data.context("data")?;
    assert_eq!(data["jj"]["version"], "0.47.2");
    assert_eq!(data["minimum"], "0.48.0");
    assert!(
        data["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("install")
    );

    // The shim directory is skipped: what's behind it is found instead.
    let real = Tools::detect_from_env(None).await;
    let real_jj = real.jj.clone().context("jj on PATH")?;
    let real_dir = real_jj.path.parent().context("dir")?.to_path_buf();
    let path = std::env::join_paths([bin.path(), real_dir.as_path()])?;
    let skipped = Tools::detect(Some(&path), Some(bin.path())).await;
    assert_eq!(skipped.jj, Some(real_jj));
    assert!(skipped.jj()?.bin().starts_with(&real_dir));

    let empty = tempfile::tempdir()?;
    let none = Tools::detect(Some(empty.path().as_os_str()), None).await;
    assert_eq!(none.jj, None);
    let err = none.jj().err().context("no jj passed the gate")?;
    assert_eq!(err.code, "failed_precondition");
    assert_eq!(err.message, "jj is not installed");

    let report = paseo_jj::doctor(&old, &[bin.path().to_path_buf()]);
    assert!(!report.jj.supported);
    assert_eq!(report.jj.version.as_deref(), Some("0.47.2"));
    assert!(
        report.warnings[0].starts_with("jj 0.47.2 at "),
        "{:?}",
        report.warnings
    );
    assert_eq!(report.worktree_roots.len(), 1);
    assert!(report.worktree_roots[0].device.is_some());
    assert!(report.worktree_roots[0].free_bytes.is_some_and(|b| b > 0));
    Ok(())
}
