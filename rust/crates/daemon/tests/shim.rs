//! The agents' `jj` and `git` shims (docs/jj.md, "Shims"), run as an agent
//! would: links to the real `paseo` binary first on `PATH`, against a real
//! jj repo. Skipped when jj or git is not installed.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use paseo_jj::agents::{ENV_AGENT, ENV_GIT, ENV_JJ, write_agents};

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    shims: PathBuf,
    jj: PathBuf,
    git: PathBuf,
    path: std::ffi::OsString,
}

fn tool(name: &str) -> Option<PathBuf> {
    paseo_jj::version::which(name, &std::env::var_os("PATH")?, None)
}

fn setup() -> anyhow::Result<Option<Env>> {
    let (Some(jj), Some(git)) = (tool("jj"), tool("git")) else {
        eprintln!("skipped: jj or git not installed");
        return Ok(None);
    };
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let shims = paseo_daemon::shim::install(&root, Path::new(env!("CARGO_BIN_EXE_paseo")))?;
    let repo = root.join("repo");
    std::fs::create_dir(&repo)?;
    std::fs::write(root.join("jj.toml"), "")?;
    let mut paths = vec![shims.clone()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let e = Env {
        _dir: dir,
        root,
        repo,
        shims,
        jj,
        git,
        path: std::env::join_paths(paths)?,
    };
    let out = e.real_jj(&["git", "init", "--colocate"]);
    anyhow::ensure!(out.status.success(), "jj git init: {}", stderr(&out));
    Ok(Some(e))
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

impl Env {
    fn isolate<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        cmd.current_dir(&self.repo)
            .env("JJ_CONFIG", self.root.join("jj.toml"))
            .env("JJ_USER", "Test")
            .env("JJ_EMAIL", "test@example.com")
            .env("HOME", &self.root)
            .env_remove(ENV_AGENT)
            .env_remove(ENV_JJ)
            .env_remove(ENV_GIT)
    }

    /// What the daemon runs: the real jj, no shim.
    fn real_jj(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(&self.jj);
        self.isolate(&mut cmd).args(args);
        cmd.output().expect("run jj")
    }

    /// `name` (`jj` or `git`) as agent `agent` runs it: the shim first on
    /// `PATH`, with the env the daemon sets.
    fn agent(&self, agent: &str, name: &str, args: &[&str]) -> Output {
        self.agent_in(&self.repo, agent, name, args)
    }

    /// [`Env::agent`] in another directory, such as a second jj workspace.
    fn agent_in(&self, dir: &Path, agent: &str, name: &str, args: &[&str]) -> Output {
        // `Command` resolves a bare name on the parent's PATH, so name the
        // link directly; its argv[0] is still `.../jj`.
        let mut cmd = Command::new(self.shims.join(name));
        self.isolate(&mut cmd)
            .current_dir(dir)
            .env("PATH", &self.path)
            .env(ENV_AGENT, agent)
            .env(ENV_JJ, &self.jj)
            .env(ENV_GIT, &self.git)
            .args(args);
        cmd.output().expect("run shim")
    }

    fn op_users(&self) -> Vec<String> {
        let out = self.real_jj(&[
            "op",
            "log",
            "--no-graph",
            "--ignore-working-copy",
            "-T",
            "self.user() ++ \"\\n\"",
        ]);
        stdout(&out)
            .lines()
            .map(|l| l.split('@').next().unwrap_or_default().to_string())
            .collect()
    }
}

#[test]
fn two_agents_commit_through_the_lock_without_divergence() -> anyhow::Result<()> {
    let Some(e) = setup()? else { return Ok(()) };
    const N: usize = 15;
    std::thread::scope(|s| {
        for agent in ["agt_a", "agt_b"] {
            let e = &e;
            s.spawn(move || {
                for i in 0..N {
                    let file = format!("{agent}-{i}.txt");
                    std::fs::write(e.repo.join(&file), format!("{i}\n")).expect("write");
                    let out = e.agent(agent, "jj", &["commit", "-m", &file, &file]);
                    assert!(out.status.success(), "{file}: {}", stderr(&out));
                }
            });
        }
    });
    let divergent = e.real_jj(&[
        "log",
        "--no-graph",
        "--ignore-working-copy",
        "-r",
        "divergent()",
        "-T",
        "change_id ++ \"\\n\"",
    ]);
    assert_eq!(stdout(&divergent).trim(), "", "{}", stderr(&divergent));
    let described = e.real_jj(&[
        "log",
        "--no-graph",
        "--ignore-working-copy",
        "-r",
        "description(glob:'agt_*')",
        "-T",
        "description",
    ]);
    assert_eq!(stdout(&described).lines().count(), 2 * N);
    let users = e.op_users();
    for agent in ["agt_a", "agt_b"] {
        assert!(
            users.iter().filter(|u| *u == agent).count() >= N,
            "{agent} in {users:?}"
        );
    }
    Ok(())
}

#[test]
fn the_shims_refuse_what_paseo_owns_and_what_shared_copies_cannot_do() -> anyhow::Result<()> {
    let Some(e) = setup()? else { return Ok(()) };
    let refused = |out: &Output| !out.status.success() && stderr(out).contains("Paseo refused");

    assert!(refused(&e.agent("agt_a", "jj", &["op", "restore", "@-"])));
    assert!(refused(&e.agent(
        "agt_a",
        "jj",
        &["workspace", "add", "../w"]
    )));
    assert!(refused(&e.agent("agt_a", "git", &["commit", "-m", "x"])));
    let status = e.agent("agt_a", "git", &["status", "--short"]);
    assert!(status.status.success(), "{}", stderr(&status));

    // `jj undo` only undoes the agent's own newest operation.
    assert!(
        e.agent("agt_a", "jj", &["describe", "-m", "a"])
            .status
            .success()
    );
    assert!(refused(&e.agent("agt_b", "jj", &["undo"])));
    let undo = e.agent("agt_a", "jj", &["undo"]);
    assert!(undo.status.success(), "{}", stderr(&undo));

    // Shared while `.jj/paseo-agents` lists two agents, and only then.
    write_agents(&e.repo, &["agt_a".into(), "agt_b".into()])?;
    let shared = e.agent("agt_a", "jj", &["new"]);
    assert!(shared.status.success(), "{}", stderr(&shared));
    let rebased = e.agent("agt_a", "jj", &["rebase", "-r", "@", "-o", "root()"]);
    assert!(rebased.status.success(), "{}", stderr(&rebased));
    assert!(refused(&e.agent("agt_a", "jj", &["commit", "-m", "all"])));
    std::fs::write(e.repo.join("a.txt"), "a\n")?;
    let mine = e.agent("agt_a", "jj", &["commit", "-m", "mine", "a.txt"]);
    assert!(mine.status.success(), "{}", stderr(&mine));
    write_agents(&e.repo, &["agt_a".into()])?;
    let alone = e.agent("agt_a", "jj", &["new"]);
    assert!(alone.status.success(), "{}", stderr(&alone));

    // Outside a jj workspace the git shim stays out of the way.
    let plain = e.root.join("plain");
    std::fs::create_dir(&plain)?;
    let init = Command::new(e.shims.join("git"))
        .args(["init", "-q"])
        .current_dir(&plain)
        .env(ENV_GIT, &e.git)
        .output()?;
    assert!(init.status.success(), "{}", stderr(&init));
    assert!(plain.join(".git").is_dir());
    Ok(())
}

#[test]
fn jj_push_through_the_shim_reaches_the_real_git() -> anyhow::Result<()> {
    let Some(e) = setup()? else { return Ok(()) };
    let remote = e.root.join("remote.git");
    let bare = Command::new(&e.git)
        .args(["init", "--bare", "-q"])
        .arg(&remote)
        .output()?;
    assert!(bare.status.success(), "{}", stderr(&bare));
    let remote_s = remote.to_string_lossy();
    for args in [
        vec!["git", "remote", "add", "origin", remote_s.as_ref()],
        vec!["commit", "-m", "first"],
        vec!["bookmark", "set", "feat", "-r", "@-"],
        vec!["git", "push", "-b", "feat"],
    ] {
        if args[0] == "commit" {
            std::fs::write(e.repo.join("f.txt"), "f\n")?;
        }
        let out = e.agent("agt_a", "jj", &args);
        assert!(out.status.success(), "jj {args:?}: {}", stderr(&out));
    }
    let pushed = Command::new(&e.git)
        .arg("--git-dir")
        .arg(&remote)
        .args(["rev-parse", "--verify", "refs/heads/feat"])
        .output()?;
    assert!(pushed.status.success(), "{}", stderr(&pushed));
    // The same push through the git shim is refused.
    let direct = e.agent("agt_a", "git", &["push", "origin", "feat"]);
    assert!(stderr(&direct).contains("jj git push -b"));
    Ok(())
}

/// 2026-12-20: two agents in jj workspaces of one repo share `main@origin`. A pushed `main`;
/// B, based on the older `main`, set `main` sideways and pushed. jj's lease matched A's
/// commit, so the push replaced it on the remote. The shim refuses that push.
#[test]
fn a_sideways_push_of_main_from_another_workspace_is_refused() -> anyhow::Result<()> {
    let Some(e) = setup()? else { return Ok(()) };
    let remote = e.root.join("remote.git");
    let bare = Command::new(&e.git)
        .args(["init", "--bare", "-q"])
        .arg(&remote)
        .output()?;
    assert!(bare.status.success(), "{}", stderr(&bare));
    let remote_main = || -> anyhow::Result<String> {
        let out = Command::new(&e.git)
            .arg("--git-dir")
            .arg(&remote)
            .args(["rev-parse", "refs/heads/main"])
            .output()?;
        Ok(stdout(&out).trim().to_string())
    };
    let ok = |dir: &Path, agent: &str, args: &[&str]| -> anyhow::Result<Output> {
        let out = e.agent_in(dir, agent, "jj", args);
        anyhow::ensure!(out.status.success(), "jj {args:?}: {}", stderr(&out));
        Ok(out)
    };
    let a = e.repo.clone();
    ok(
        &a,
        "agt_a",
        &["git", "remote", "add", "origin", &remote.to_string_lossy()],
    )?;
    std::fs::write(a.join("base.txt"), "base\n")?;
    ok(&a, "agt_a", &["commit", "-m", "base"])?;
    ok(&a, "agt_a", &["bookmark", "set", "main", "-r", "@-"])?;
    ok(&a, "agt_a", &["git", "push", "-b", "main"])?;

    let b = e.root.join("b");
    // Colocated, jj adds a git worktree: name the real git, not a shim on the host's PATH.
    let git = format!("git.executable-path={:?}", e.git.to_string_lossy());
    let add = e.real_jj(&[
        "--config",
        &git,
        "workspace",
        "add",
        "-r",
        "main",
        &b.to_string_lossy(),
    ]);
    assert!(add.status.success(), "{}", stderr(&add));

    // A lands on main.
    std::fs::write(a.join("a.txt"), "a\n")?;
    ok(&a, "agt_a", &["commit", "-m", "a work"])?;
    ok(&a, "agt_a", &["bookmark", "set", "main", "-r", "@-"])?;
    ok(&a, "agt_a", &["git", "push", "-b", "main"])?;
    let a_main = remote_main()?;

    // B, still on the old main, moves main sideways and pushes.
    std::fs::write(b.join("b.txt"), "b\n")?;
    ok(&b, "agt_b", &["commit", "-m", "b work"])?;
    ok(&b, "agt_b", &["bookmark", "set", "main", "-r", "@-"])?;
    let refused = e.agent_in(&b, "agt_b", "jj", &["git", "push", "-b", "main"]);
    assert!(!refused.status.success(), "the sideways push went through");
    let msg = stderr(&refused);
    assert!(msg.contains("Paseo refused `jj git push`"), "{msg}");
    assert!(msg.contains("main@origin (move sideways"), "{msg}");
    assert!(msg.contains("--paseo-allow-rewrite"), "{msg}");
    assert_eq!(remote_main()?, a_main, "A's commit left the remote");

    // Rewriting a feature bookmark stays allowed.
    ok(&b, "agt_b", &["bookmark", "set", "feat", "-r", "@-"])?;
    ok(&b, "agt_b", &["git", "push", "-b", "feat"])?;
    ok(
        &b,
        "agt_b",
        &["describe", "-r", "@-", "-m", "b work, reworded"],
    )?;
    ok(&b, "agt_b", &["git", "push", "-b", "feat"])?;

    // The override rewrites main on purpose.
    ok(
        &b,
        "agt_b",
        &["git", "push", "-b", "main", "--paseo-allow-rewrite"],
    )?;
    assert_ne!(remote_main()?, a_main);
    Ok(())
}

/// 2026-12-20: another session rewrote the commit a workspace was built on while the workspace
/// had edits jj had not recorded yet. jj's `update-stale` checks out the rewritten commit and
/// strands those edits in a divergent copy, reverting them on disk. Through the shim it keeps
/// every edit on `@`, and an edit that clashes with the rewrite becomes a jj conflict.
#[test]
fn update_stale_through_the_shim_keeps_unrecorded_edits() -> anyhow::Result<()> {
    let Some(e) = setup()? else { return Ok(()) };
    let ok = |dir: &Path, agent: &str, args: &[&str]| -> anyhow::Result<Output> {
        let out = e.agent_in(dir, agent, "jj", args);
        anyhow::ensure!(out.status.success(), "jj {args:?}: {}", stderr(&out));
        Ok(out)
    };
    let a = e.repo.clone();
    std::fs::write(a.join("f.txt"), "l1\nl2\nl3\n")?;
    std::fs::write(a.join("c.txt"), "c\n")?;
    ok(&a, "agt_a", &["commit", "-m", "base"])?;
    ok(&a, "agt_a", &["bookmark", "set", "base", "-r", "@-"])?;

    let b = e.root.join("b");
    let git = format!("git.executable-path={:?}", e.git.to_string_lossy());
    let add = e.real_jj(&[
        "--config",
        &git,
        "workspace",
        "add",
        "-r",
        "base",
        &b.to_string_lossy(),
    ]);
    assert!(add.status.success(), "{}", stderr(&add));
    ok(&b, "agt_b", &["describe", "-m", "b work"])?;
    std::fs::write(b.join("g.txt"), "recorded\n")?;
    ok(&b, "agt_b", &["util", "snapshot"])?;
    // Edits jj has not recorded yet.
    std::fs::write(b.join("f.txt"), "l1\nl2\nl3 edited\n")?;
    std::fs::write(b.join("h.txt"), "new file\n")?;
    std::fs::write(b.join("c.txt"), "b's c\n")?;

    // A rewrites the commit B is built on.
    ok(&a, "agt_a", &["new", "base"])?;
    std::fs::write(a.join("c.txt"), "a's c\n")?;
    std::fs::write(a.join("k.txt"), "from a\n")?;
    ok(
        &a,
        "agt_a",
        &["squash", "--into", "@-", "--use-destination-message"],
    )?;

    let st = e.agent_in(&b, "agt_b", "jj", &["st"]);
    assert!(stderr(&st).contains("stale"), "{}", stderr(&st));
    let team = ok(&b, "agt_b", &["team", "status"])?;
    assert!(
        stdout(&team).contains("Stale since operation"),
        "{}",
        stdout(&team)
    );
    assert!(
        stdout(&team).contains("by agt_a (squash"),
        "{}",
        stdout(&team)
    );

    let recovered = ok(&b, "agt_b", &["workspace", "update-stale"])?;
    let report = stderr(&recovered);
    assert!(
        report.contains("Paseo updated this stale workspace"),
        "{report}"
    );
    assert!(report.contains("by agt_a"), "{report}");
    assert!(report.contains("with conflicts"), "{report}");

    let read = |f: &str| std::fs::read_to_string(b.join(f)).unwrap_or_default();
    assert_eq!(read("f.txt"), "l1\nl2\nl3 edited\n");
    assert_eq!(read("h.txt"), "new file\n");
    assert_eq!(read("g.txt"), "recorded\n");
    assert_eq!(
        read("k.txt"),
        "from a\n",
        "B's @ is not on the rewritten base"
    );
    let c = read("c.txt");
    assert!(
        c.contains("b's c") && c.contains("a's c") && c.contains("<<<<<<<"),
        "{c}"
    );
    let divergent = e.real_jj(&["log", "--no-graph", "-r", "divergent()", "-T", "commit_id"]);
    assert_eq!(stdout(&divergent), "", "a divergent copy is left");
    ok(&b, "agt_b", &["st"])?;
    Ok(())
}

#[test]
fn team_claims_and_selective_recovery_share_one_checkout() -> anyhow::Result<()> {
    let Some(e) = setup()? else { return Ok(()) };
    write_agents(&e.repo, &["agt_a".into(), "agt_b".into()])?;
    let a = |args: &[&str]| e.agent("agt_a", "jj", args);
    let b = |args: &[&str]| e.agent("agt_b", "jj", args);
    std::fs::create_dir(e.repo.join("src"))?;
    std::fs::write(e.repo.join("src/a"), "original")?;
    std::fs::write(e.repo.join("b"), "peer")?;
    assert!(a(&["team", "claim", "src/a"]).status.success());
    let overlap = b(&["team", "claim", "b", "src"]);
    assert!(!overlap.status.success() && stderr(&overlap).contains("agt_a"));
    assert!(!stdout(&a(&["team", "status"])).contains("claim agt_b"));
    assert!(!b(&["team", "claim", "../outside"]).status.success());
    assert!(!b(&["commit", "-m", "oops", "./src/a"]).status.success());
    assert!(b(&["team", "claim", "b"]).status.success());
    assert!(a(&["team", "save", "start"]).status.success());
    assert!(!a(&["team", "save", "start"]).status.success());
    std::fs::write(e.repo.join("src/a"), "new")?;
    std::fs::write(e.repo.join("b"), "peer updated")?;
    assert!(b(&["commit", "-m", "peer", "b"]).status.success());
    let recovered = b(&["team", "recover", "agt_a", "start", "src/a"]);
    assert!(recovered.status.success(), "{}", stderr(&recovered));
    assert_eq!(stdout(&recovered), "original");
    assert_eq!(
        stdout(&a(&["team", "recover", "agt_a", "start", "b"])),
        "peer"
    );
    assert_eq!(std::fs::read_to_string(e.repo.join("src/a"))?, "new");
    assert_eq!(std::fs::read_to_string(e.repo.join("b"))?, "peer updated");
    assert!(a(&["team", "release"]).status.success());
    assert!(b(&["team", "claim", "src"]).status.success());
    write_agents(&e.repo, &["agt_a".into()])?;
    assert!(a(&["team", "claim", "src/a"]).status.success());
    Ok(())
}
