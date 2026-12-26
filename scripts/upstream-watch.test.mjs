import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const SCRIPT = fileURLToPath(new URL("./upstream-watch.sh", import.meta.url));
const IDENTITY = {
  GIT_AUTHOR_NAME: "t",
  GIT_AUTHOR_EMAIL: "t@example.com",
  GIT_COMMITTER_NAME: "t",
  GIT_COMMITTER_EMAIL: "t@example.com",
};

function setup(t) {
  const dir = mkdtempSync(join(tmpdir(), "upstream-watch-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const git = (cwd, ...args) =>
    execFileSync("git", args, {
      cwd: join(dir, cwd),
      env: { ...process.env, ...IDENTITY },
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    }).trim();
  const commit = (repo, file, text) => {
    writeFileSync(join(dir, repo, file), text);
    git(repo, "add", ".");
    git(repo, "commit", "-qm", `${repo} ${file}`);
    git(repo, "push", "-q", "origin", "HEAD:main");
  };
  const stub = (name, body) => {
    writeFileSync(join(dir, name), `#!/bin/bash\n${body}\n`);
    chmodSync(join(dir, name), 0o755);
  };
  git(".", "init", "-q", "--bare", "-b", "main", "upstream.git");
  git(".", "clone", "-q", "upstream.git", "upstream");
  commit("upstream", "shared", "one\n");
  git(".", "clone", "-q", "--bare", "upstream.git", "fork.git");
  git(".", "clone", "-q", "fork.git", "fork");
  commit("fork", "fork-only", "fork\n");

  const at = (name) => join(dir, name);
  const agents = (status, extra) =>
    writeFileSync(at("agents.json"), JSON.stringify([{ id: "agt_1", status, ...extra }]));
  agents("idle");
  stub(
    "paseo",
    `case "$1" in
  run) echo "$*" >> "${at("runs")}"; [ ! -e "${at("no-run")}" ] || exit 1; echo '{"id":"agt_1"}' ;;
  call) [ ! -e "${at("down")}" ] || exit 1; cat "${at("agents.json")}" ;;
esac`,
  );
  stub(
    "build",
    `echo "$*" >> "${at("builds")}"; [ ! -e "${at("types-fail")}" ] || [ "$5" != typecheck ]`,
  );
  stub("curl", `echo "$*" >> "${at("alerts")}"`);
  const lines = (name) =>
    existsSync(at(name)) ? readFileSync(at(name), "utf8").trim().split("\n") : [];
  return {
    git,
    commit,
    agents,
    runs: () => lines("runs").length,
    lastRun: () => lines("runs").at(-1),
    alerts: () => lines("alerts").length,
    builds: () => lines("builds").length,
    flag: (name) => writeFileSync(at(name), ""),
    unflag: (name) => rmSync(at(name)),
    main: () => git("fork.git", "rev-parse", "main"),
    synced: (rev) =>
      spawnSync("git", ["merge-base", "--is-ancestor", rev, "upstream-sync"], {
        cwd: at("fork.git"),
      }).status === 0,
    upstream: () => git("upstream", "rev-parse", "HEAD"),
    watch: (mode = "hourly") =>
      spawnSync("bash", [SCRIPT, mode], {
        encoding: "utf8",
        env: {
          ...process.env,
          ...IDENTITY,
          PATH: `${dir}:${process.env.PATH}`,
          RS_CI_NTFY: "test-topic",
          UPSTREAM_WATCH_STATE: at("state"),
          UPSTREAM_WATCH_FORK: at("fork.git"),
          UPSTREAM_WATCH_UPSTREAM: at("upstream.git"),
          UPSTREAM_WATCH_PASEO: at("paseo"),
          UPSTREAM_WATCH_BUILD: at("build"),
          UPSTREAM_WATCH_CWD: dir,
        },
      }).status,
  };
}

test("does nothing without new upstream commits", (t) => {
  const w = setup(t);
  assert.equal(w.watch(), 0);
  assert.deepEqual([w.builds(), w.runs(), w.alerts()], [0, 0, 0]);
});

test("merges clean commits into the branch once and leaves main alone", (t) => {
  const w = setup(t);
  const main = w.main();
  w.commit("upstream", "new", "new\n");
  assert.equal(w.watch(), 0);
  assert.ok(w.synced(w.upstream()));
  assert.ok(w.synced(main));
  assert.equal(w.main(), main);
  const builds = w.builds();
  assert.equal(w.watch(), 0);
  assert.deepEqual([w.builds(), w.runs(), w.alerts()], [builds, 0, 0]);
});

test("a conflict starts one agent, and none while it works", (t) => {
  const w = setup(t);
  w.commit("fork", "shared", "fork\n");
  w.commit("upstream", "shared", "upstream\n");
  assert.equal(w.watch(), 0);
  assert.equal(w.runs(), 1);
  assert.match(w.lastRun(), /--mode auto/);
  assert.match(w.lastRun(), /1 files conflict/);
  assert.equal(w.watch(), 0);
  assert.equal(w.runs(), 1, "the same commit is not handed over twice");
  w.commit("upstream", "shared", "upstream again\n");
  w.agents("running");
  assert.equal(w.watch(), 0);
  assert.equal(w.watch("daily"), 0);
  assert.equal(w.runs(), 1);
  w.agents("idle", { background_tasks: 1 });
  assert.equal(w.watch(), 0);
  assert.equal(w.runs(), 1, "its checks still run in the background");
  w.agents("idle");
  assert.equal(w.watch(), 0);
  assert.equal(w.runs(), 2);
});

test("a failed typecheck starts an agent and pushes nothing", (t) => {
  const w = setup(t);
  w.commit("upstream", "new", "new\n");
  w.flag("types-fail");
  assert.equal(w.watch(), 0);
  assert.match(w.lastRun(), /typecheck failed/);
  assert.equal(w.synced(w.upstream()), false);
});

test("alerts once about an agent that waits for a person", (t) => {
  const w = setup(t);
  assert.equal(w.watch("daily"), 0);
  assert.equal(w.runs(), 1);
  assert.match(w.lastRun(), /Once it is on main, .*delete this clone's own rust\/target/);
  w.agents("blocked");
  w.watch("daily");
  w.watch("daily");
  assert.deepEqual([w.runs(), w.alerts()], [1, 1]);
});

test("an unreachable daemon alerts and starts no second agent", (t) => {
  const w = setup(t);
  assert.equal(w.watch("daily"), 0);
  w.flag("down");
  assert.equal(w.watch("daily"), 1);
  assert.deepEqual([w.runs(), w.alerts()], [1, 1]);
});

test("a failed hand-over alerts and is tried again", (t) => {
  const w = setup(t);
  w.commit("fork", "shared", "fork\n");
  w.commit("upstream", "shared", "upstream\n");
  w.flag("no-run");
  assert.equal(w.watch(), 1);
  assert.equal(w.alerts(), 1);
  w.unflag("no-run");
  assert.equal(w.watch(), 0);
  assert.equal(w.runs(), 2);
});
