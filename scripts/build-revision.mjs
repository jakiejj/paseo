// The short commit a build came from. This is the only place a revision is computed: build
// scripts set PASEO_BUILD_REVISION from it, and the Rust build (rust/crates/protocol/build.rs)
// reads that same variable, so every surface shows one string per build.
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
