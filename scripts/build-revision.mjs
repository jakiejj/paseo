// The short commit a build came from, and the build stamp (when it ran). This is the only place
// either is computed: build scripts set PASEO_BUILD_REVISION and PASEO_BUILD_STAMP from them, and
// the Rust build (rust/crates/protocol/build.rs) reads those same variables, so every surface
// shows one label per build: `<stamp>-<first 8 of revision>`, e.g. `2612140748-c8c76e54`.
//
// Order: an explicit PASEO_BUILD_REVISION (CI), then the jj working-copy parent (@ when it holds
// changes, else @-), then git. Returns "" when none is available.
import { spawnSync } from "node:child_process";

const SHORT_LENGTH = 9;

function capture(command, args, cwd) {
  const result = spawnSync(command, args, { cwd, encoding: "utf8" });
  if (result.error || result.status !== 0) return "";
  return result.stdout.trim();
}

// Pacific time (America/Los_Angeles) `YYMMDDHHMM`, set explicitly so the build machine's zone
// does not matter. An explicit PASEO_BUILD_STAMP wins, so a CI run that builds the daemon and the
// apps separately stamps them all alike. Matches `pacific_stamp` in rust/crates/protocol/build.rs.
export function buildStamp({ env = process.env, now = new Date() } = {}) {
  const explicit = env.PASEO_BUILD_STAMP?.trim();
  if (explicit) return explicit;
  const parts = Object.fromEntries(
    new Intl.DateTimeFormat("en-US", {
      timeZone: "America/Los_Angeles",
      year: "2-digit",
      month: "2-digit",
      day: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
      hourCycle: "h23",
    })
      .formatToParts(now)
      .map((p) => [p.type, p.value]),
  );
  return `${parts.year}${parts.month}${parts.day}${parts.hour}${parts.minute}`;
}

export function buildRevision({ cwd, env = process.env } = {}) {
  const explicit = env.PASEO_BUILD_REVISION?.trim();
  if (explicit) return explicit.slice(0, SHORT_LENGTH);

  const empty = capture("jj", ["log", "-r", "@", "--no-graph", "-T", "empty"], cwd);
  if (empty === "true" || empty === "false") {
    const rev = empty === "true" ? "@-" : "@";
    const id = capture("jj", ["log", "-r", rev, "--no-graph", "-T", "commit_id"], cwd);
    if (id) return id.slice(0, SHORT_LENGTH);
  }

  const git = capture("git", ["rev-parse", `--short=${SHORT_LENGTH}`, "HEAD"], cwd);
  return git;
}
