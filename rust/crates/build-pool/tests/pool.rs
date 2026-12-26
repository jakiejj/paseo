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
            // TEMP(build-metrics): remove after 2027-01-06
            "PASEO_BUILD_METRICS",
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
    // TEMP(build-metrics): remove after 2027-01-06
    let rows = metrics(&p);
    let waited = &rows[1];
    assert_eq!(waited["heavyBusyQueued"], 1);
    assert_eq!(waited["heavyBusyAdmitted"], 0);
    assert!(waited["waitSecs"]["heavy"].as_f64().expect("heavy wait") > 0.);
    assert_eq!(waited["mode"], "exec");
    assert!(waited["signal"].is_null());
    assert_eq!(
        fs::read_dir(p.root().join("queue")).expect("queue").count(),
        0
    );
}

/// Turbo's strict mode starts tasks without the variables that name the permit.
#[test]
fn nested_exec_without_the_environment_uses_its_ancestors_permit() {
    let p = Fixture::new();
    let mut job = Job::start(p.command(BIN).args([
        "exec",
        "--",
        "sh",
        "-ec",
        r#"
        env -u PASEO_BUILD_PERMIT -u PASEO_BUILD_OWNER -u PASEO_BUILD_ACTIVE \
            sh -c '"$POOL_BIN" exec -- touch "$HOME/nested"; true'
        while [ -d "$HOME" ] && [ ! -e release ]; do sleep 0.05; done
    "#,
    ]));
    until(|| p.root().join("nested").exists());
    // A process outside the job still waits.
    let mut next = Job::start(
        p.command(BIN)
            .args(["exec", "--", "touch", "second"])
            .stderr(p.log("second.log")),
    );
    p.wait_log("second.log", "waiting");
    assert!(!p.root().join("second").exists());
    fs::write(p.root().join("release"), "").expect("release");
    assert!(job.wait().success());
    assert!(next.wait().success());
    assert!(p.root().join("second").exists());
}

// TEMP(build-metrics): remove after 2027-01-06
fn metrics(p: &Fixture) -> Vec<serde_json::Value> {
    fs::read_to_string(p.root().join("builds.jsonl"))
        .expect("read build log")
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).expect("parse row")["metrics"].clone()
        })
        .collect()
}

// TEMP(build-metrics): remove after 2027-01-06
#[test]
fn metrics_preserve_signals_exit_codes_and_output_even_if_sampling_fails() {
    let p = Fixture::new();
    let run = |enabled: &str, script: &str| {
        p.command(BIN)
            .env("PASEO_BUILD_METRICS", enabled)
            .args(["exec", "--", "sh", "-c", script])
            .output()
            .expect("run command")
    };
    assert_eq!(run("1", "kill -TERM $$").status.code(), Some(1));
    assert_eq!(metrics(&p)[0]["signal"], 15);
    assert!(run("0", "true").status.success());
    let log = fs::read_to_string(p.root().join("builds.jsonl")).expect("read build log");
    assert!(!log.lines().last().expect("last job").contains("metrics"));
    // An unreadable sample in an unused permit must not affect the first permit.
    fs::write(
        p.root().join("limits.json"),
        r#"{"slots":2,"heavy":2,"freeDiskGib":0,"freeMemoryMib":0}"#,
    )
    .expect("write limits");
    fs::create_dir_all(p.root().join("heavy-1/owner")).expect("break sampling");
    let out = run("1", "printf hello; printf world >&2; exit 42");
    assert_eq!(out.status.code(), Some(42));
    assert_eq!(out.stdout, b"hello");
    assert_eq!(out.stderr, b"world");
    let rows = metrics(&p);
    assert!(rows[2]["heavyBusyQueued"].is_null());
    assert!(rows[2]["heavyBusyAdmitted"].is_null());
    assert_eq!(rows[2]["class"], "heavy");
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
fn a_second_project_goes_next_when_the_first_fills_the_pool() {
    let p = Fixture::new();
    fs::write(
        p.root().join("limits.json"),
        r#"{"slots":2,"heavy":2,"freeDiskGib":0,"freeMemoryMib":0}"#,
    )
    .expect("write limits");
    for name in ["one", "one-copy", "two"] {
        let dir = p.root().join(name);
        fs::create_dir(&dir).expect("project");
        let git = |args: &[&str]| {
            let done = p.command("git").current_dir(&dir).args(args).status();
            assert!(done.expect("run git").success());
        };
        git(&["init", "-q"]);
        let project = name.trim_end_matches("-copy");
        let url = format!("https://example.invalid/{project}.git");
        git(&["remote", "add", "origin", &url]);
    }
    let start = |dir: &str, name: &str, script: &str| {
        Job::start(
            p.command(BIN)
                .current_dir(p.root().join(dir))
                .args(["exec", "--", "sh", "-ec", script])
                .stderr(p.log(&format!("{name}.log"))),
        )
    };
    let hold = |name: &str| {
        let script = format!(
            "touch $HOME/{name}.started; \
             while [ -d \"$HOME\" ] && [ ! -e $HOME/{name}.release ]; do sleep 0.05; done"
        );
        let job = start("one", name, &script);
        until(|| p.root().join(format!("{name}.started")).exists());
        job
    };
    // One project may fill the pool.
    let mut first = hold("first");
    let mut second = hold("second");
    let wait = |dir: &str, name: &str| {
        let job = start(dir, name, &format!("echo {name} >> $HOME/order"));
        p.wait_log(&format!("{name}.log"), "waiting");
        job
    };
    // Checkouts of one repository share its turn, and take turns inside it: "early" waits for
    // the others because its checkout already has a job running.
    let mut jobs = [
        wait("one", "early"),
        wait("one-copy", "copy"),
        wait("two", "other"),
    ];
    fs::write(p.root().join("first.release"), "").expect("release");
    assert!(first.wait().success());
    for job in &mut jobs {
        assert!(job.wait().success());
    }
    let order = fs::read_to_string(p.root().join("order")).expect("order");
    assert_eq!(order, "other\ncopy\nearly\n");
    fs::write(p.root().join("second.release"), "").expect("release");
    assert!(second.wait().success());
}

#[test]
fn more_checkouts_than_permits_take_turns() {
    let p = Fixture::new();
    for name in ["a", "b", "c"] {
        let dir = p.root().join(name);
        fs::create_dir(&dir).expect("checkout");
        for args in [
            &["init", "-q"][..],
            &["remote", "add", "origin", "https://example.invalid/p.git"],
        ] {
            let done = p.command("git").current_dir(&dir).args(args).status();
            assert!(done.expect("run git").success());
        }
    }
    let start = |dir: &str, name: &str, script: &str| {
        Job::start(
            p.command(BIN)
                .current_dir(p.root().join(dir))
                .args(["exec", "--", "sh", "-ec", script])
                .stderr(p.log(&format!("{name}.log"))),
        )
    };
    let mut holder = start(
        "a",
        "holder",
        "touch $HOME/started; \
         while [ -d \"$HOME\" ] && [ ! -e $HOME/release ]; do sleep 0.05; done",
    );
    until(|| p.root().join("started").exists());
    let mut jobs = ["a1", "a2", "a3", "b1", "b2", "c1"].map(|name| {
        let job = start(&name[..1], name, &format!("echo {name} >> $HOME/order"));
        p.wait_log(&format!("{name}.log"), "waiting");
        job
    });
    fs::write(p.root().join("release"), "").expect("release");
    assert!(holder.wait().success());
    for job in &mut jobs {
        assert!(job.wait().success());
    }
    // One permit, so nobody is ever running when it frees: only past turns tell a from c.
    let order = fs::read_to_string(p.root().join("order")).expect("order");
    assert_eq!(order, "b1\nc1\na1\nb2\na2\na3\n");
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
            "steps": [{"dir": ".", "cmd": ["mkdir", "made"]}, {"dir": "made", "cmd": ["sh", "-ec", r#"
                cd ..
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
    // TEMP(build-metrics): remove after 2027-01-06
    let rows = metrics(&p);
    assert_eq!(rows[0]["recipe"], "check");
    assert_eq!(rows[1]["step"], 1);
    assert_eq!(rows[2]["joined"], true);
    assert!(rows[2]["waitSecs"]["shared"].as_f64().expect("shared wait") > 0.);
    assert_eq!(rows[0]["inputId"].as_str().expect("input id").len(), 64);
    assert_eq!(rows[0]["inputId"], rows[3]["inputId"]);
    assert_ne!(rows[0]["inputId"], rows[1]["inputId"]);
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

#[test]
fn trunk_target_seeds_new_checkouts() {
    let p = Fixture::new();
    // Rustup finds its toolchain through the real home.
    let home = std::path::PathBuf::from(std::env::var_os("HOME").expect("home"));
    let dir = |key: &str, name: &str| {
        std::env::var_os(key).map_or_else(|| home.join(name), std::path::PathBuf::from)
    };
    let (cargo_home, rustup_home) = (dir("CARGO_HOME", ".cargo"), dir("RUSTUP_HOME", ".rustup"));
    let toolchain = Path::new(env!("CARGO")).parent().expect("cargo folder");
    let old = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(toolchain.to_owned()).chain(std::env::split_paths(&old)),
    )
    .expect("path");
    let cmd = |program: &str, dir: &Path| {
        let mut cmd = p.command(program);
        cmd.current_dir(dir)
            .env("CARGO_HOME", &cargo_home)
            .env("RUSTUP_HOME", &rustup_home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            // The toolchain itself, not a wrapper that needs the real home.
            .env("PATH", &path);
        for key in [
            "CARGO_TARGET_DIR",
            "PASEO_BUILD_REVISION",
            "PASEO_BUILD_STAMP",
            "PASEO_BUILD_SEED",
            "RUSTC_WRAPPER",
        ] {
            cmd.env_remove(key);
        }
        cmd
    };
    let run = |cmd: &mut Command| {
        let out = cmd.output().expect("run");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    };
    let git = |dir: &Path, args: &[&str]| {
        let (ok, text) = run(cmd("git", dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args));
        assert!(ok, "git {args:?}: {text}");
    };
    let write = |path: std::path::PathBuf, text: &str| {
        fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        fs::write(path, text).expect("write");
    };
    git(
        p.root(),
        &["init", "-q", "--bare", "-b", "main", "origin.git"],
    );
    git(p.root(), &["clone", "-q", "origin.git", "one"]);
    let one = p.root().join("one");
    write(
        one.join("Cargo.toml"),
        "[workspace]\nmembers=['lib','app']\nresolver='2'\n",
    );
    write(one.join(".gitignore"), "target\n");
    write(
        one.join("lib/Cargo.toml"),
        "[package]\nname='seed-lib'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(one.join("lib/src/lib.rs"), "pub const N: u8 = 1;\n");
    write(
        one.join("app/Cargo.toml"),
        "[package]\nname='seed-app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nseed-lib={path='../lib'}\n",
    );
    write(
        one.join("app/src/main.rs"),
        "fn main() { println!(\"{} {}\", seed_lib::N, env!(\"CARGO_MANIFEST_DIR\")); }\n",
    );
    write(
        one.join("paseo.json"),
        r#"{"buildPool":{"recipes":{"app":{"steps":[{"dir":".","cmd":["cargo","build","-v","--offline"]}]}}}}"#,
    );
    git(&one, &["checkout", "-q", "-B", "main"]);
    let (ok, text) = run(cmd("cargo", &one).args(["generate-lockfile", "--offline"]));
    assert!(ok, "{text}");
    git(&one, &["add", "."]);
    git(&one, &["commit", "-qm", "one"]);

    let seed = || run(cmd(BIN, &one).args(["run", "app", "--seed"]));
    let (ok, text) = seed();
    assert!(!ok && text.contains("remote trunk"), "unpushed: {text}");
    git(&one, &["push", "-q", "origin", "main"]);
    let (ok, text) = seed();
    assert!(ok, "{text}");

    let status = || {
        let out = cmd(BIN, &one).arg("status").output().expect("status");
        serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("json")["snapshots"].clone()
    };
    let head = run(cmd("git", &one).args(["rev-parse", "HEAD"])).1;
    let shown = status();
    assert_eq!(shown.as_array().map(Vec::len), Some(1), "{shown}");
    assert_eq!(shown[0]["commit"], head.trim());
    assert_eq!(shown[0]["project"], "origin");
    assert!(
        shown[0]["rust"]
            .as_str()
            .is_some_and(|r| r.starts_with("rustc "))
    );
    assert!(shown[0]["ageHours"].as_f64().is_some_and(|h| h < 1.0));
    // A snapshot made by an older binary.
    let base = fs::read_dir(p.root().join("rust")).expect("rust").next();
    let about = base
        .expect("one")
        .expect("entry")
        .path()
        .join("snapshot/about");
    fs::remove_file(about).expect("remove");
    assert_eq!(status(), serde_json::json!([{"ageHours": 0.0}]));

    let build = |name: &str| {
        let dir = p.root().join(name);
        run(cmd(BIN, &dir).args(["exec", "--", "cargo", "build", "-v", "--offline"]))
    };
    let app = |name: &str| run(&mut cmd("target/debug/seed-app", &p.root().join(name))).1;
    git(p.root(), &["clone", "-q", "origin.git", "two"]);
    let two = p.root().join("two").canonicalize().expect("two");
    let (ok, text) = build("two");
    assert!(ok && text.contains("Fresh seed-lib"), "{text}");
    assert_eq!(app("two").trim(), format!("1 {}/app", two.display()));

    // Different content keeps an older time than the snapshot.
    git(p.root(), &["clone", "-q", "origin.git", "three"]);
    let lib = p.root().join("three/lib/src/lib.rs");
    fs::write(&lib, "pub const N: u8 = 3;\n").expect("edit");
    let old = std::time::SystemTime::now() - Duration::from_secs(86_400);
    fs::File::options()
        .write(true)
        .open(&lib)
        .and_then(|f| f.set_modified(old))
        .expect("old time");
    let (ok, text) = build("three");
    assert!(ok, "{text}");
    assert!(app("three").starts_with("3 "), "{text}");

    git(p.root(), &["clone", "-q", "origin.git", "four"]);
    let dir = p.root().join("four");
    let (ok, text) = run(cmd(BIN, &dir).env("PASEO_BUILD_SEED", "0").args([
        "exec",
        "--",
        "cargo",
        "build",
        "-v",
        "--offline",
    ]));
    assert!(ok && text.contains("Compiling seed-lib"), "{text}");

    // Force the first build into slot 1. When both are free the same project
    // should reuse that target, even though slot 0 comes first.
    write(
        p.root().join("limits.json"),
        r#"{"slots":2,"heavy":1,"freeDiskGib":0,"freeMemoryMib":0}"#,
    );
    let hold = |slot: &str| {
        let file = fs::File::open(p.root().join(slot).join("lock")).expect("slot lock");
        file.try_lock().expect("idle slot");
        file
    };
    let recipe = || run(cmd(BIN, &one).args(["run", "app"]));
    let zero = hold("slot-0");
    assert!(recipe().0);
    drop(zero);
    let (ok, text) = recipe();
    assert!(
        ok && text.contains("slot-1") && text.contains("Fresh seed-lib"),
        "{text}"
    );

    // Bound the wait so a regression cannot block on our own lock.
    let one_lock = hold("slot-1");
    let mut fallback = Job::start(
        cmd(BIN, &one)
            .args(["run", "app"])
            .stderr(p.log("fallback.log")),
    );
    assert!(fallback.wait().success());
    drop(one_lock);
    p.wait_log("fallback.log", "slot-0");
    p.wait_log("fallback.log", "Compiling seed-lib");

    let log = fs::read_to_string(p.root().join("builds.jsonl")).expect("log");
    let seeds: Vec<_> = log
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("line")["seed"].clone())
        .collect();
    assert_eq!(
        serde_json::json!(seeds),
        serde_json::json!([null, "hit", "hit", "off", null, null, null])
    );
    // Every job says what it ran and where, so the log can be grouped by checkout and command.
    for line in log.lines() {
        let row: serde_json::Value = serde_json::from_str(line).expect("line");
        assert!(
            row["command"].as_str().is_some_and(|c| c.contains("cargo")),
            "{line}"
        );
        assert!(row["cwd"].as_str().is_some_and(|c| !c.is_empty()), "{line}");
    }
    let left: Vec<_> = fs::read_dir(&two)
        .expect("two")
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with(".paseo-seed"))
        .collect();
    assert!(left.is_empty(), "{left:?}");

    // `origin` is the upstream repository here; the snapshot came from the fork.
    git(
        p.root(),
        &["clone", "-q", "-o", "fork", "origin.git", "five"],
    );
    let five = p.root().join("five");
    git(p.root(), &["init", "-q", "--bare", "upstream.git"]);
    git(&five, &["remote", "add", "origin", "../upstream.git"]);
    let (ok, text) = build("five");
    assert!(ok && text.contains("Fresh seed-lib"), "{text}");
    let (ok, text) = run(cmd(BIN, &five).args(["run", "app", "--seed"]));
    assert!(ok, "{text}");
}

#[test]
fn npm_ci_shares_one_install_and_falls_back_without_damaging_the_snapshot() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let p = Fixture::new();
    fs::write(
        p.root().join("limits.json"),
        r#"{"slots":2,"heavy":2,"freeDiskGib":0,"freeMemoryMib":0}"#,
    )?;
    let bin = p.root().join("tools");
    fs::create_dir(&bin)?;
    let tool = |name: &str, script: &str| -> std::io::Result<()> {
        let path = bin.join(name);
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
    };
    tool("node", "echo node-version")?;
    tool(
        "npm",
        r#"
case "$1" in
  --version) echo npm-version;;
  run) echo prepared >> "$HOME/hooks";;
  ci)
    echo install >> "$HOME/count"
    while [ ! -f "$HOME/release" ]; do sleep .02; done
    mkdir -p node_modules app/node_modules
    ln -sfn ../app node_modules/app
    cat patch.js > app/node_modules/result
    ;;
esac"#,
    )?;
    let path = std::env::join_paths([bin.clone(), "/usr/bin".into(), "/bin".into()])?;
    let checkout = |name: &str| -> anyhow::Result<_> {
        let dir = p.root().join(name);
        for folder in [
            ".git/objects",
            ".git/refs",
            "app/node_modules",
            "node_modules",
            "dist",
        ] {
            fs::create_dir_all(dir.join(folder))?;
        }
        fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n")?;
        fs::write(
            dir.join(".git/config"),
            "[remote \"origin\"]\nurl = fixture\n",
        )?;
        fs::write(dir.join(".gitignore"), "node_modules/\ndist/\n")?;
        fs::write(dir.join("dist/package.json"), name)?;
        fs::write(dir.join("package.json"), r#"{"workspaces":["app"]}"#)?;
        fs::write(dir.join("app/package.json"), "{}")?;
        fs::write(
            dir.join("package-lock.json"),
            r#"{"packages":{"node_modules/app":{"link":true,"resolved":"app"}}}"#,
        )?;
        fs::write(dir.join("patch.js"), "patched")?;
        fs::write(dir.join("app/node_modules/result"), "stale")?;
        fs::write(
            dir.join("paseo.json"),
            r#"{"buildPool":{"recipes":{"check":{"installs":[{"dir":".","manager":"npm","inputs":["patch.js"]}],"steps":[]}}}}"#,
        )?;
        Ok(dir)
    };
    let a = checkout("a")?;
    let b = checkout("b")?;
    let install = |root: &Path, flags: &[&str]| {
        Job::start(
            p.command(BIN)
                .current_dir(root)
                .env("PATH", &path)
                .env_remove("PASEO_BUILD_REVISION")
                .env_remove("PASEO_BUILD_SEED")
                .args(["exec", "--", "npm", "ci"])
                .args(flags),
        )
    };
    let start = |root: &Path| install(root, &[]);
    let count = || fs::read_to_string(p.root().join("count")).map(|s| s.lines().count());
    let mut first = start(&a);
    p.wait_log("count", "install");
    let mut second = start(&b);
    until(|| p.root().join("heavy-1/owner").exists());
    fs::write(p.root().join("release"), "")?;
    assert!(first.wait().success() && second.wait().success());
    if count()? == 2 {
        // A filesystem without reflinks can only install privately.
        let probe = p.root().join("probe");
        let file = fs::File::open(p.root().join("count"))?;
        #[cfg(target_os = "linux")]
        assert!(rustix::fs::ioctl_ficlone(fs::File::create(probe)?, file).is_err());
        #[cfg(target_os = "macos")]
        assert!(
            rustix::fs::fclonefileat(
                file,
                rustix::fs::CWD,
                probe,
                rustix::fs::CloneFlags::empty()
            )
            .is_err()
        );
        return Ok(());
    }
    assert_eq!(count()?, 1);
    assert_eq!(
        fs::read_to_string(b.join("node_modules/app/node_modules/result"))?,
        "patched"
    );
    assert_eq!(fs::read_to_string(p.root().join("hooks"))?, "prepared\n");
    fs::write(b.join("app/node_modules/result"), "local")?;
    assert!(start(&b).wait().success());
    assert_eq!(
        fs::read_to_string(b.join("app/node_modules/result"))?,
        "patched"
    );
    assert_eq!(count()?, 1);
    // Flags that cannot change what a lockfile installs share it. Others can change its result.
    let flags = ["--prefer-offline", "--no-audit", "--no-fund"];
    assert!(install(&b, &flags).wait().success());
    assert_eq!(count()?, 1);
    assert!(install(&b, &["--ignore-scripts"]).wait().success());
    assert_eq!(count()?, 2);
    fs::write(p.root().join("count"), "install\n")?;
    tool("cp", "exit 1")?;
    assert!(start(&b).wait().success());
    assert_eq!(count()?, 2);
    tool("cp", "exec /bin/cp \"$@\"")?;
    assert!(start(&b).wait().success());
    assert_eq!(count()?, 2);
    fs::write(b.join("patch.js"), "changed")?;
    assert!(start(&b).wait().success());
    assert_eq!(count()?, 3);

    // A branch that keeps changing its inputs does not push out the trunk's install.
    let land = || -> anyhow::Result<()> {
        for args in [
            &["add", "-A"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "t",
            ],
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        ] {
            assert!(
                p.command("git")
                    .current_dir(&a)
                    .args(args)
                    .status()?
                    .success()
            );
        }
        Ok(())
    };
    let edit = |root: &Path, text: &str| -> anyhow::Result<usize> {
        fs::write(root.join("patch.js"), text)?;
        assert!(start(root).wait().success());
        Ok(count()?)
    };
    land()?;
    assert_eq!(edit(&a, "patched")?, 3);
    assert_eq!(edit(&b, "branch 1")?, 4);
    assert_eq!(edit(&b, "branch 2")?, 5);
    assert_eq!(edit(&a, "patched")?, 5);
    // Once the trunk moves on, its old install is the first to go.
    fs::write(a.join("patch.js"), "landed")?;
    land()?;
    assert_eq!(edit(&a, "landed")?, 6);
    assert_eq!(edit(&b, "branch 2")?, 6);

    // A merge resolution can be on disk before Git records it in the index.
    let manifest = "app/package.json";
    fs::write(a.join(manifest), r#"{"name":"resolved"}"#)?;
    let stages = r#"
        base=$(git rev-parse HEAD:app/package.json)
        {
            printf '0 %s\tapp/package.json\n' "$base"
            printf '100644 %s 1\tapp/package.json\n' "$base"
            printf '100644 %s 2\tapp/package.json\n' "$(git rev-parse HEAD:package.json)"
            printf '100644 %s 3\tapp/package.json\n' "$(git rev-parse HEAD:paseo.json)"
        } | git update-index --index-info
        test "$(git ls-files -u -- app/package.json | wc -l)" -eq 3
    "#;
    assert!(
        p.command("sh")
            .current_dir(&a)
            .args(["-ec", stages])
            .status()?
            .success()
    );
    assert!(start(&a).wait().success());
    assert_eq!(count()?, 7);
    assert!(
        p.command("git")
            .current_dir(&a)
            .args(["add", manifest])
            .status()?
            .success()
    );
    assert!(start(&a).wait().success());
    assert_eq!(count()?, 7);
    fs::write(a.join(manifest), r#"{"name":"edited"}"#)?;
    assert!(start(&a).wait().success());
    assert_eq!(count()?, 8);
    Ok(())
}
