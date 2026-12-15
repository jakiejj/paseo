// The short commit a build came from, and the build stamp (when that commit was committed). This is the only place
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

// Pacific time (America/Los_Angeles) `YYMMDDHHMM` for a moment, set explicitly so the build
// machine's zone does not matter. Matches `pacific_stamp` in rust/crates/protocol/build.rs.
export function pacificStamp(at) {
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
      .formatToParts(at)
      .map((p) => [p.type, p.value]),
  );
  return `${parts.year}${parts.month}${parts.day}${parts.hour}${parts.minute}`;
}

// Committer time of a revision in Unix seconds: jj first, then git. null when neither knows it.
export function commitSeconds({ cwd, revision }) {
  if (!revision) return null;
  const jj = capture(
    "jj",
    [
      "log",
      "-r",
      revision,
      "--no-graph",
      "--ignore-working-copy",
      "-T",
      'committer.timestamp().format("%s")',
    ],
    cwd,
  );
  const git = /^\d+$/.test(jj) ? jj : capture("git", ["show", "-s", "--format=%ct", revision], cwd);
  return /^\d+$/.test(git) ? Number(git) : null;
}

// The stamp of the label: the COMMIT time of the built revision, Pacific `YYMMDDHHMM`. Same
// revision, same stamp, on every host and every rebuild. An explicit PASEO_BUILD_STAMP wins.
// Returns "" when the revision's commit time is unknown (the label then falls back to
// `<version>-<revision>`).
export function buildStamp({
  cwd,
  env = process.env,
  revision = buildRevision({ cwd, env }),
} = {}) {
  const explicit = env.PASEO_BUILD_STAMP?.trim();
  if (explicit) return explicit;
  const secs = commitSeconds({ cwd, revision });
  return secs === null ? "" : pacificStamp(new Date(secs * 1000));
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
