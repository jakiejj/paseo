# Shared Rust build cache (proposal)

**Status, 2026-12-22: proposal.** The `build.rs` part of step 1 is approved and written; it lands with the 2026-12-22 upstream batch, so do not redo it. The rest of step 1 is open. Steps 2 and 3 are not approved or started. This covers Rust builds that go through [`paseo-build`](rs-ci.md#concurrent-builds). [Workspace caches](workspace-caches.md) covers the copies made when a workspace is created.

## Recommendation

1. **Stop the build label from invalidating every crate.** A missing file watched by `rust/crates/protocol/build.rs` makes Cargo rebuild `paseo-protocol` and everything that depends on it on each command, even with no edits. No cache is needed for this part.
2. **Log what each pool job compiled**, so the next step rests on numbers.
3. **If first builds in new checkouts still cost enough**, let the pool publish copy-on-write snapshots of a warm target built from `main`, and start new targets from them.

Step 3 has a gate, given in [Rollout](#rollout).

## Evidence

### Measured on Bakery, 2026-12-22

Compile times come from file times in Cargo's fingerprint folders, on a loaded host with three heavy permits busy. Pool job records hold only a pass time, so they give no durations.

- **Unedited crates recompile.** Clone D had no source change after 10:41 in the five crates below or in their dependencies. Both runs rebuilt the same unit hashes. `paseo-agents` is downstream and could not start until 89 s and 65 s in.

  | Crate            | 12:31 run | 12:52 run |
  | ---------------- | --------- | --------- |
  | `paseo-protocol` | 16 s      | 15 s      |
  | `paseo-core`     | 100 s     | 125 s     |
  | `paseo-jj`       | 20 s      | 25 s      |
  | `paseo-skills`   | 32 s      | 17 s      |
  | `paseo-plugins`  | 72 s      | 44 s      |

  Units overlap, so the columns do not add up to elapsed time.

- **The missing file is enough to cause it.** The script watches `.git/HEAD` and `.jj/repo/op_heads`. The Git clones have no `.jj`. In a two-crate scratch workspace with the same two lines, a repeat build with no change recompiled both crates. With the missing path removed, both were `Fresh`.
- **Watching only files that exist does not fix it.** In the scratch workspace, touching `HEAD` recompiled both crates with the label unchanged. So did changing the label.
- **Clone paths do not matter to unit identity.** `paseo-protocol` has the same unit hash in clones B, C and D. A scratch target copied to another path was `Fresh` when source times were kept, and recompiled when they were new.
- **Third-party crates are warm.** Between 11:30 and 12:39, clones B and D compiled none. Clone C compiled 47, for package selections its target had not seen.
- **Package selection multiplies work.** `-p paseo-agents` and `-p paseo-daemon` turn on different dependency features, so each builds its own `paseo-core`. Clone C's target got five `paseo-core` library variants today, counting `check` and `build`.
- **Copied targets can give wrong results.** Both cases were reproduced in the scratch workspace:
  - A source file with different content but an older time than the target was `Fresh`. Cargo kept the other checkout's code.
  - A program using `env!("CARGO_MANIFEST_DIR")` was `Fresh` and printed the other checkout's path.
- **Disk.** Clone D's target is 39 GiB, of which 1.8 GiB is exclusive to it. Its debug `incremental/` is about 17 GiB. Pool slot 0 uses 7.5 GiB. The disk has 46 GiB free with a 20 GiB floor.

### Read in code

- In a jj workspace `.jj/repo` is a file, so the watched path is missing there too. In the main jj checkout, each jj operation changes `op_heads`.
- `paseo-build run` unpacks sources with new times and sets a per-revision label. Its slot target therefore never reuses workspace crates.
- `paseo-new-target` copies `/mnt/data/paseo-rs-seed-target`, which no longer exists. It does not check source times, so it is open to the first wrong result above.
- The pool's `cache/` holds `node_modules` snapshots by lockfile and toolchain, published by atomic rename. `turbo/` is Turbo's own cache, currently used by another project. Neither covers Cargo.

### Assumed

- A large share of today's load comes from the label. The per-unit times support it, but nobody has measured load with the label fixed.
- M1 and M2 behave the same way. The cause is in shared code. No Mac was measured.

## Step 1: label only labelled builds

- **Written, not landed.** `protocol/build.rs` takes the revision from `PASEO_BUILD_REVISION` only and stops watching jj and Git files. With no revision set, the label is the plain version, as in a release. If a revision is set without `PASEO_BUILD_STAMP`, it still looks up that commit's time, because the Mac deploy wrapper sets only the revision. In a Git clone, repeating `cargo check -p paseo-core` took 0.3 s and compiled nothing, after a first run of 59 s.
- The deploy wrapper, CI and the desktop, iOS and Android scripts already set the revision. They keep their labels.
- **Open.** `paseo-build run` sets the two variables only for recipes with `outputs`. Checks do not ship a binary.
- **Open.** The holder test and provider parity share one target, and only parity clears the label. Clear it in both, after confirming the holder test does not need it.

Deploy builds still recompile workspace crates once per commit, because the label changes. Their Cargo step took 65 to 253 s on 2026-12-21 and 546 s in the last run on 2026-12-22. Setting the label from the daemon binary at startup would avoid most of that. It touches more code, so treat it as separate work.

Until step 3 exists, touch every file under `rust/` after copying a target by hand.

## Step 2: record what was compiled

After each job the pool appends one line to `builds.jsonl` in its root: project, tool and subcommand, wait time, run time, exit code, workspace units compiled, third-party units compiled, and whether the target was new. Units are fingerprint folders whose `invoked.timestamp` is newer than the job's start. Cargo treats that layout as internal, so an unreadable folder records `null` and never fails the job.

`paseo-build status` adds a 24-hour summary:

```json
"cargo24h": { "jobs": 41, "noWorkspaceCompile": 12, "newTargets": 3, "runSecs": 5210, "waitSecs": 3300 }
```

The figures above only show the format.

## Step 3: target snapshots

This extends the `node_modules` snapshot code in `rust/crates/build-pool/src/cache.rs`: same locks, atomic publish and generations.

**Key.** Project, OS, architecture and `rustc -vV`. Leave out the lockfile, features, profile and flags: Cargo checks those itself and rebuilds what differs. The snapshot is only a starting point.

**Writing.** A recipe marked `"seed": true` runs in a pool slot. The pool publishes a clone of that slot's target if the recipe exits 0 and the pinned revision is on `main`. It leaves out `incremental/`; the scratch copy stayed `Fresh` without it. The recipe should build the package selections agents use most, according to step 2.

**Source times.** Each snapshot stores the path, content hash and modification time of every tracked file its build could read. A checkout that adopts the snapshot then:

1. gives each file with the same path and hash the recorded time
2. gives every other file the current time, including files the snapshot does not know
3. gives the current time to all files of a package whose dep-info names an absolute checkout path, which today means `paseo-codegen` and `paseo-daemon`
4. hashes the files from step 1 again and gives the current time to any that changed meanwhile

In the scratch workspace, restoring times for equal files kept the unedited crate `Fresh` and recompiled the edited one.

Pool slots do the same between recipes, using a list of the last tree unpacked there. Delete the list before unpacking and write it before building. A missing list means every file gets the current time. Compare only with the last tree: going from A to B and back to A must not restore A's old times.

**Use without new commands.** When a gated Cargo command starts and its target directory does not exist, the pool clones the snapshot to a temporary sibling, sets the source times and renames it into place. Existing targets are never touched. `paseo-new-target` becomes a call to the same code.

**Concurrency.** Readers hold a shared lock while cloning. A writer builds a `.pending-` directory and renames it under an exclusive lock. Two jobs adopting the same target race on the rename, and the loser deletes its copy.

**Cancelled builds.** They are never published. An adopted target that is later interrupted is handled by Cargo as usual.

**Trust.** Agents run as one Unix user, so the pool cannot stop a hostile agent from editing a snapshot. The rules prevent accidents: only the pool writes, only from a pinned `main` revision, never from an `exec` checkout. Deleting the snapshot directory is always safe.

**CI and deploy.** Deploy builds neither read nor write snapshots. They keep their own clone, target and profile, so a bad snapshot cannot reach a shipped binary.

**Disk.** Keep one Rust generation per key. An unchanged clone shares its blocks, but an old snapshot can hold up to its full size once the slot moves on. Skip publishing unless free space exceeds `freeDiskGib` plus the slot target's size. If the pool reaches the floor, delete Rust snapshots before pausing admission.

**Failure.** Any error removes the temporary copy, prints one line and runs the original command with a cold target. `PASEO_BUILD_SEED=0` turns adoption off. Do not add the switch to `limits.json`: installed binaries reject unknown keys.

**macOS.** The existing clone code uses APFS clones there. Each Mac keeps its own snapshots.

## Options compared

| Option                                | Helps here                                                                                                                     | Limits and risks                                                                                                                                                                                                                                | Verdict                                      |
| ------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------- |
| Fix the label                         | Every `check`, `build` and `test` in every checkout, on every host                                                             | Does not help the first build in a new checkout                                                                                                                                                                                                 | **Step 1**                                   |
| Pool target snapshots                 | First build in a new checkout: workspace libraries, test binaries, proc macros and links, for the selections the recipe covers | No help after an edit. Needs the source time rules. Uses disk                                                                                                                                                                                   | **Step 3, gated**                            |
| sccache on local disk                 | Library crates with equal inputs, across paths with `SCCACHE_BASEDIRS`                                                         | Skips incremental crates by default, and all our workspace crates are incremental. Never caches binaries or test binaries; proc macros are opt-in. The label is an input, so it would miss until step 1 lands. Adds a second store and a server | Reject. It mostly serves crates already warm |
| sccache shared by hosts               | M1 and M2 could share with each other                                                                                          | Same limits. Bakery's Linux output is useless to the Macs. Adds a network service and a wider trust boundary                                                                                                                                    | Reject                                       |
| One `CARGO_TARGET_DIR` for all clones | Nothing safely                                                                                                                 | Clones produce the same unit hashes, so they overwrite each other, and Cargo can accept another clone's code as fresh. Cargo's build lock would also serialize the three permits                                                                | Reject. Wrong results                        |
| Merge identical requests              | Same recipe, revision and environment                                                                                          | `share` already does this for overlapping runs. Agents mostly use `exec` on different edits, which cannot be merged                                                                                                                             | Keep as is                                   |
| Cargo's own features                  | `checksum-freshness` would replace the source time rules. `feature-unification` would cut variants                             | Both are unstable, as are fine-grained locking and shared object storage. The installed stable 1.100.1 cannot use them                                                                                                                          | Recheck when stable                          |

Sources: [Cargo build cache](https://doc.rust-lang.org/stable/cargo/reference/build-cache.html), [Cargo unstable features](https://doc.rust-lang.org/nightly/cargo/reference/unstable.html), [sccache and Rust](https://github.com/mozilla/sccache/blob/main/docs/Rust.md).

**Test results.** Do not cache them. Our Rust tests use real processes, ports, clocks, Git and jj, which no practical key covers. A cached pass would hide flaky and host-specific failures. `share` is the limit: it joins overlapping runs of one revision, and a later request runs again.

**npm, tsc and vitest.** No change. Recipes already restore `node_modules` by lockfile, and nothing measured here points to a TypeScript gap.

## Rollout

| Step             | Experiment                                                                                                                                                  | Keep it if                                                                                                             |
| ---------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| 1. Label         | In a Git clone and a jj workspace, run `cargo test -p paseo-agents --test lifecycle --no-run` twice, make a commit elsewhere in the tree, then run it again | The second and third runs compile no workspace units, and a deploy build still shows its label                         |
| 2. Log           | Collect one week of normal work                                                                                                                             | Counts match `cargo -v` on three sampled jobs                                                                          |
| 3. Snapshots     | From the log, add up run time of jobs with a new target                                                                                                     | Build it only if they take at least 10% of heavy run time                                                              |
| 3. After a trial | Time the same first command in new clones, alternating with and without a snapshot, five each                                                               | Median time falls by at least half, no wrong-result test fails, and the disk floor never pauses the pool because of it |

The 10% and one-half thresholds are proposals. No speedup is promised before these runs.

## Tests

Add them to the existing `build-pool` suite, using small Cargo workspaces:

- With no revision set, a repeat build is `Fresh` in a Git clone, a jj workspace and an unpacked archive. A set revision appears in the label.
- Different content with an older time is recompiled after adoption.
- A to B to A in one slot compiles A's code.
- A crate using `env!("CARGO_MANIFEST_DIR")` reports the adopting checkout.
- A file edited while times are being set is recompiled.
- A failed, killed or non-`main` seed run publishes nothing.
- Two concurrent adopters both finish, and pruning waits for readers.
- Without copy-on-write, or with a damaged snapshot, the command still runs.

## Questions for you

1. **Can a hand-run `cargo build` show the plain version instead of a commit label?** Answered: yes (2026-12-22). To label a local build, set `PASEO_BUILD_REVISION`.
2. **Should step 3 wait for a week of numbers?** Recommended: yes. Step 1 may remove most of the cost.
3. **Should the label move to daemon startup, so deploys stop recompiling workspace crates?** Recommended: yes, as separate work after step 1.
