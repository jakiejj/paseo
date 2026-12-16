---
name: paseo-build
description: Coordinate implementation, builds, tests and parallel agent work on a Paseo RS host. Use for development tasks that need verification, including fan-out, dependency installs and choosing project recipes.
---

# Shared builds

From the project root, run `paseo-build list` and read the matching recipe in
`paseo.json`. Use the project's test scope and approval rules. If the helper is
unavailable, follow the project's documented commands and serialize heavy jobs.

- For parallel work, share the current workspace by default and split ownership
  by files or packages. If edits need isolation, use a Paseo-managed workspace.
  Avoid Claude's `isolation: "worktree"`, `EnterWorktree` and direct
  `git worktree add`. Use the same host build pool in either case.
- Before cleaning up an authorized temporary workspace, verify the work landed,
  check for active agents, terminals and local edits, and run
  `paseo workspace nested <id>`. Leave any nested checkout for review, even if
  Git cannot read it. Archive through Paseo only after these checks pass.
- Give each
  agent a focused check. Keep editing, reviewing and running small independent
  tests while larger checks queue. Name one owner for integrated verification.
- Submit `paseo-build run <recipe>` as soon as the relevant edits are ready.
  It pins the current jj snapshot. A Git-only checkout must be clean. Use
  `--revision <commit>` for an explicit baseline. Never substitute a baseline
  for verification of local changes.
- Use the same recipe, revision and environment for identical work. Recipes
  marked `share` can combine overlapping requests. Avoid repeated installs or
  full builds in each agent. Keep steps that use each other's outputs together.
- Use `paseo-build exec -- <command>` for noninteractive heavy checks that need
  local settings, Git metadata or output in the checkout. Coordinate writers.
  Run watch processes and services separately. A nested recipe cannot wait on
  its parent.
- Check `paseo-build status` on the host doing the work when a job waits.
  Never delete a lease, override the host budget or retry in another checkout
  to bypass a queue. Each host schedules independently.
- After integration compare the tested revision to the final changes. Verify
  uncovered changes once, then report checks, failures and any untested areas.
