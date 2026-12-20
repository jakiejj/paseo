#![cfg(unix)]

use std::{
    fs,
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_paseo-build");

// No unbounded waits if a regression deadlocks a nested command or leaks a lease.
fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for build pool"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

struct Job(Child);

impl Job {
    fn start(cmd: &mut Command) -> Self {
        Self(cmd.spawn().expect("start command"))
    }

    fn wait(&mut self) -> ExitStatus {
        until(|| self.0.try_wait().expect("poll child").is_some());
        self.0.wait().expect("reap child")
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("test root");
        fs::write(
            dir.path().join("limits.json"),
            r#"{"slots":1,"heavy":1,"freeDiskGib":0,"freeMemoryMib":0}"#,
        )
        .expect("write limits");
        Self(dir)
    }

    fn root(&self) -> &Path {
        self.0.path()
    }

    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(self.root())
            .env("HOME", self.root())
            .env("PASEO_BUILD_HOME", self.root())
            .env("POOL_BIN", BIN)
            .env("JJ_USER", "Test")
            .env("JJ_EMAIL", "test@example.invalid");
        for key in [
            "PASEO_BUILD_PERMIT",
            "PASEO_BUILD_OWNER",
            "PASEO_BUILD_ACTIVE",
            "PASEO_BUILD_PRIORITY",
            "PASEO_CARGO_GATED",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
        ] {
            cmd.env_remove(key);
        }
        cmd
    }

    fn wait_log(&self, file: &str, message: &str) {
        until(|| fs::read_to_string(self.root().join(file)).is_ok_and(|log| log.contains(message)));
    }

    fn log(&self, file: &str) -> Stdio {
        fs::File::create(self.root().join(file))
            .expect("log")
            .into()
    }
}

#[test]
fn nested_exec_uses_one_permit_while_other_builds_queue() {
    let p = Fixture::new();
    let mut first = Job::start(p.command(BIN).args([
        "exec",
        "--",
        "sh",
        "-ec",
        r#"
        test "$PASEO_CARGO_GATED" = 1
        test -n "$PASEO_BUILD_PERMIT"
        "$POOL_BIN" exec -- touch nested
        if "$POOL_BIN" run nested 2>error; then exit 2; fi
        grep -q 'nested' error
        while [ -d "$HOME" ] && [ ! -e release ]; do sleep 0.05; done
    "#,
    ]));
    until(|| p.root().join("nested").exists());
    let mut next = Job::start(
        p.command(BIN)
            // A stale environment references the same path but a different owner.
            .env(
                "PASEO_BUILD_PERMIT",
                p.root().canonicalize().expect("root").join("heavy-0"),
            )
            .env("PASEO_BUILD_OWNER", "previous-build")
            .args(["exec", "--", "sh", "-c", "touch second; exit 37"])
            .stderr(p.log("second.log")),
    );
    p.wait_log("second.log", "waiting");
    assert!(!p.root().join("second").exists());
    fs::write(p.root().join("release"), "").expect("release");
    assert!(first.wait().success());
    assert_eq!(next.wait().code(), Some(37));
    assert!(p.root().join("second").exists());
    assert_eq!(
        fs::read_dir(p.root().join("queue")).expect("queue").count(),
        0
    );
}

#[test]
fn deploy_priority_waiters_pass_normal_waiters_in_arrival_order() {
    let p = Fixture::new();
    let mut holder = Job::start(p.command(BIN).args([
        "exec",
        "--",
        "sh",
        "-ec",
        "touch started; while [ -d \"$HOME\" ] && [ ! -e release ]; do sleep 0.05; done",
    ]));
    until(|| p.root().join("started").exists());
    let waiter = |name: &str, priority: Option<&str>| {
        let mut cmd = p.command(BIN);
        if let Some(priority) = priority {
            cmd.env("PASEO_BUILD_PRIORITY", priority);
        }
        cmd.args(["exec", "--", "sh", "-c", &format!("echo {name} >> order")])
            .stderr(p.log(&format!("{name}.log")));
        let job = Job::start(&mut cmd);
        p.wait_log(&format!("{name}.log"), "waiting");
        job
    };
    let mut normal = waiter("normal", None);
    let mut first = waiter("first", Some("deploy"));
    let mut second = waiter("second", Some("deploy"));
    // A priority waiter waits for the running holder instead of preempting it.
    assert!(!p.root().join("order").exists());
    fs::write(p.root().join("release"), "").expect("release");
    assert!(holder.wait().success());
    for job in [&mut normal, &mut first, &mut second] {
        assert!(job.wait().success());
    }
    assert_eq!(
        fs::read_to_string(p.root().join("order")).expect("order"),
        "first\nsecond\nnormal\n"
    );
}

#[test]
fn unknown_build_priority_is_rejected() {
    let p = Fixture::new();
    let out = p
        .command(BIN)
        .env("PASEO_BUILD_PRIORITY", "urgent")
        .args(["exec", "--", "touch", "entered"])
        .output()
        .expect("run");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("PASEO_BUILD_PRIORITY"));
    assert!(!p.root().join("entered").exists());
}

#[test]
fn supervisor_crash_preserves_a_live_group_then_reclaims_the_permit() {
    let p = Fixture::new();
    // Recreate the on-disk state after SIGKILL without leaving an orphan or
    // relying on PID 1 to reap it in a CI container.
    let mut survivor = Job::start(p.command("sleep").arg("30").process_group(0));
    let heavy = p.root().join("heavy-0");
    fs::create_dir(&heavy).expect("permit");
    fs::write(heavy.join("pgid"), survivor.0.id().to_string()).expect("record group");
    fs::create_dir(p.root().join("queue")).expect("queue");
    fs::write(p.root().join("queue/000-heavy-stale"), "").expect("stale ticket");
    let mut next = Job::start(
        p.command(BIN)
            .args(["exec", "--", "touch", "entered"])
            .stderr(p.log("next.log")),
    );
    p.wait_log("next.log", "busy");
    assert!(!p.root().join("entered").exists());
    assert!(!p.root().join("queue/000-heavy-stale").exists());
    survivor.0.kill().expect("finish survivor");
    survivor.wait();
    assert!(next.wait().success());
    assert!(p.root().join("entered").exists());
    assert!(!heavy.join("pgid").exists());
}

#[test]
fn concurrent_checks_join_and_clean_up_even_after_a_later_failure() {
    if matches!(Command::new("jj").arg("--version").output(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        eprintln!("skipping jj fixture, executable unavailable");
        return;
    }
    let p = Fixture::new();
    let repo = p.root().join("repo");
    assert!(
        p.command("jj")
            .args(["git", "init", "--colocate", "repo"])
            .status()
            .expect("init")
            .success()
    );
    let config = serde_json::json!({
        "buildPool": {"recipes": {"check": {
            "share": true,
            "steps": [{"dir": ".", "cmd": ["sh", "-ec", r#"
                test ! -e scratch
                test "$(cat input)" = original
                echo changed > input
                touch scratch "$TMPDIR/temp"
                mkdir -p "$CARGO_TARGET_DIR"
                echo run >> "$CARGO_TARGET_DIR/history"
                echo "$CARGO_TARGET_DIR" >> "$HOME/starts"
                while [ -d "$HOME" ] && [ ! -e "$HOME/release" ]; do sleep 0.05; done
                if [ -f "$HOME/fail" ]; then exit 31; fi
            "#]}]
        }}}
    });
    fs::write(repo.join("paseo.json"), config.to_string()).expect("recipe");
    fs::write(repo.join("input"), "original").expect("input");
    assert!(
        p.command("jj")
            .current_dir(&repo)
            .args(["commit", "-m", "fixture", "paseo.json", "input"])
            .status()
            .expect("commit")
            .success()
    );
    let run = || {
        let mut cmd = p.command(BIN);
        cmd.current_dir(&repo).args(["run", "check"]);
        cmd
    };
    let mut first = Job::start(&mut run());
    p.wait_log("starts", "targets");
    let mut joined = Job::start(run().stderr(p.log("joined.log")));
    p.wait_log("joined.log", "waiting for");
    fs::write(p.root().join("release"), "").expect("release");
    assert!(first.wait().success());
    assert!(joined.wait().success());
    p.wait_log("joined.log", "joined");
    let starts = fs::read_to_string(p.root().join("starts")).expect("starts");
    assert_eq!(starts.lines().count(), 1);
    let job = p.root().join("slot-0/job");
    assert!(!job.exists());
    fs::write(p.root().join("fail"), "").expect("failure flag");
    assert_eq!(Job::start(&mut run()).wait().code(), Some(31));
    assert!(!job.exists());
    assert_eq!(
        fs::read_to_string(repo.join("input")).expect("original"),
        "original"
    );
    let history = Path::new(starts.trim()).join("history");
    assert_eq!(
        fs::read_to_string(history).expect("warm target"),
        "run\nrun\n"
    );
}

#[test]
fn raw_build_commands_queue_while_interactive_commands_keep_their_stdio() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let p = Fixture::new();
    let bin = p.root().join("real");
    let shims = p.root().join("build-shims");
    fs::create_dir(&bin).expect("build shim fixture");
    fs::create_dir(&shims).expect("build shim fixture");
    let npm = bin.join("npm");
    fs::write(
        &npm,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo version; exit 0; fi
test -n "$PASEO_BUILD_PERMIT" || exit 1
printf '%s\n' "$@" > "$HOME/args"
"$POOL_BIN" exec -- touch "$HOME/nested"
"#,
    )
    .expect("build shim fixture");
    fs::set_permissions(&npm, fs::Permissions::from_mode(0o755)).expect("build shim fixture");
    symlink(BIN, shims.join("npm")).expect("build shim fixture");
    let path = std::env::join_paths([shims.clone(), bin, "/usr/bin".into(), "/bin".into()])
        .expect("build shim fixture");
    let tool = || {
        let mut c = p.command(shims.join("npm").to_str().expect("build shim fixture"));
        c.env("PATH", &path);
        c
    };
    let mut first = Job::start(p.command(BIN).args([
        "exec",
        "--",
        "sh",
        "-ec",
        "touch started; while [ -d \"$HOME\" ] && [ ! -f release ]; do sleep 0.05; done",
    ]));
    until(|| p.root().join("started").exists());
    let mut second = Job::start(
        tool()
            .args(["run", "build", "--", "two words"])
            .stderr(p.log("build.log")),
    );
    p.wait_log("build.log", "waiting");
    assert!(!p.root().join("args").exists());
    assert_eq!(
        tool()
            .arg("--version")
            .output()
            .expect("build shim fixture")
            .stdout,
        b"version\n"
    );
    fs::write(p.root().join("release"), "").expect("build shim fixture");
    assert!(first.wait().success());
    assert!(second.wait().success());
    assert!(p.root().join("nested").exists());
    assert_eq!(
        fs::read_to_string(p.root().join("args")).expect("build shim fixture"),
        "run\nbuild\n--\ntwo words\n"
    );
}
