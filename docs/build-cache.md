# Shared Rust build cache

`paseo-build` starts the first Cargo build in a new checkout from a copy-on-write snapshot of a warm target built from `main`. This covers Rust builds that go through [`paseo-build`](rs-ci.md#concurrent-builds). [Workspace caches](workspace-caches.md) covers the copies made when a workspace is created.

## Use

- **Read.** Nothing to do. A snapshot applies when `cargo` starts through the shim, or through `paseo-build exec -- cargo …`, and its target folder does not exist. An existing target is never touched. A `cargo` nested in a script that already holds a permit does not adopt.
- **Write.** Run `paseo-build run rust-seed --seed --revision <commit>` on each host. The commit must be on the remote trunk as last fetched. Snapshots are kept per remote URL: the remote named `fork` if the checkout has one, otherwise `origin`. Every step of the recipe must be a `cargo` build in one Cargo workspace. Nothing runs this on a schedule. An old snapshot still helps, because third-party crates and unedited workspace crates stay valid. `paseo-build status` lists each snapshot's commit, Rust version and age under `snapshots`.
- **Turn off.** `PASEO_BUILD_SEED=0`. Deploy builds (`PASEO_BUILD_PRIORITY=deploy`) and builds with `PASEO_BUILD_REVISION` set never read a snapshot.
- **Reset.** Delete the contents of `rust/` in the pool root while the pool is idle.

`--seed` is a flag because installed binaries reject recipe fields they do not know. A new field in `paseo.json` would break every recipe on hosts that have not upgraded.

## A hit is always a copy-on-write clone

Never byte-copy, hard-link or symlink a target. A byte copy costs the disk and time the snapshot is meant to save, and links let one checkout change another's files.

The pool and the checkout must be on the same Btrfs or APFS volume. Otherwise the command runs with a cold target and the log says `no-cow`. The clone call is probed first, because `cp -c` on macOS byte-copies within a volume that has no `clonefile`, such as HFS+.

## File times

Cargo compares file times, so a copied target can give wrong results. The rules:

- **A snapshot comes from an empty target.** A slot's long-lived target holds units built from older trees. Once their times are reset, Cargo could accept them.
- **Source times only move forward.** The clone's files all get the time adoption started. Sources that differ from the snapshot's record are then touched. Setting sources back to their recorded times would also work for this target, but another target folder in the same checkout could then accept old code.
- **Pool slots may move times back.** Between recipes a slot restores the times of files equal to the last tree unpacked there. The tree is private and has one target. Compare only with the last tree: going from A to B and back to A must not restore A's old times.
- **A moved symlink stops reuse.** Cargo reads the time of the file a link points to, which can be old. If a recorded link differs, the command builds cold.
- **Units nobody can vouch for are dropped** when publishing, and Cargo rebuilds them:
  - those that embed the publisher's paths: `env!("CARGO_MANIFEST_DIR")`, `env!("CARGO_BIN_EXE_…")` in integration tests, a runtime use of `env!("OUT_DIR")`, generated code that uses `file!()`, and build scripts that print an absolute source path. Cargo would call them fresh, and an adopted test would run the publisher's binary.
  - those that read a file the snapshot does not record, such as one in `node_modules` or outside the repository.
- **A recipe that edits its own sources publishes nothing.** Slots forget the files a job changed, and reuse nothing after a recipe with `installs`.

**Known limit.** A procedural macro that reads the current folder or `CARGO_MANIFEST_DIR` at expansion time can put the publisher's path into a crate without telling Cargo. `rust-embed` does this in debug builds. No crate here does. Before you add one, make the snapshot drop its consumers.

The code reads Cargo's internal layout (`build/<package>/<hash>/`). If a Cargo release changes it, publishing stops with an error and the log records `null` unit counts.

## Trust and disk

- Agents run as one Unix user, so the pool cannot stop a hostile agent from editing a snapshot. The rules prevent accidents: only `--seed` writes, only from a trunk revision, never from an `exec` checkout.
- A bad snapshot cannot reach a shipped binary, because deploy builds do not read one.
- Each project, Cargo workspace and toolchain keeps one snapshot. When the pool reaches its disk floor it deletes snapshots before it pauses admission.

## Build log

Each finished job appends a line to `builds.jsonl` in the pool root: tool, working directory, command, wait and run time, exit code, units compiled, and `seed` (`hit`, `missing`, `no-cow`, `off`, `failed`). Arguments can hold secrets, so only Cargo's are logged, and those only up to `--`. `pool-events.jsonl` records each snapshot the disk floor removed or refused, with the free space at that moment; `paseo-build status` shows the last ten as `snapshotEvents`. `paseo-build status` sums the last 24 hours of Cargo jobs in `cargo24h`. Use it to see whether first builds hit and whether repeat builds compile nothing.

<!-- TEMP(build-metrics): remove after 2027-01-06 -->

The temporary `metrics` field groups repeat recipe steps and breaks down wait time. A joined request has only `at` and `metrics` because it ran no command. A null peak means the command set no measurable new high for child memory.
Set `PASEO_BUILD_METRICS=0` to disable collection. After 2027-01-06, use `rg -F 'TEMP(build-metrics)'` to find the code to remove.

## Build label

A label compiled into `paseo-protocol` recompiles every crate that depends on it. `paseo-build run` sets one only for recipes with `outputs`, and the holder test and provider parity share a target without one. `rust/crates/protocol/build.rs` sets a label only when `PASEO_BUILD_REVISION` is given and watches no jj or Git files, so repeating a command compiles nothing.

Deploy builds still recompile workspace crates once per commit. Setting the label when the daemon starts would avoid most of that.

## Evidence

### With a snapshot

Measured on M2, 2026-12-22: the first `cargo check -p paseo-daemon` in a new clone at the snapshot's own commit, two build jobs, one run each way. Cold took 151 s and compiled 508 third-party units. With a snapshot it took 29 s, 21 s of it in Cargo, and compiled 3. The 18 workspace units still compiled include everything downstream of the `build.rs` label. The snapshot is 753 MB, and making it took 173 s.

### Against sccache

Measured on M2, 2026-12-22, at 62508c62d with sccache 0.22.0. Every run used two build jobs, and first builds ran in new clones. Both caches were filled by the three `rust-seed` builds. "Best settings" means `SCCACHE_BASEDIRS` set to the clone, `SCCACHE_ALLOW_INCREMENTAL=cache` and `SCCACHE_CACHE_PROC_MACROS=1`. The host was in use (load 7 to 21), so ignore differences of a few seconds.

| Command                                           | No cache  | Snapshot | sccache, best settings |
| ------------------------------------------------- | --------- | -------- | ---------------------- |
| First `cargo check -p paseo-daemon`               | 156–184 s | 26 s     | 140–157 s              |
| First `cargo test -p paseo-agents --no-run`       | 76–94 s   | 51–57 s  | 33–39 s                |
| The same test build after an edit to `paseo-core` | 9–10 s    | 10 s     | 30–33 s                |
| Cache size                                        | none      | 3.9 GB   | 0.6 GB                 |

- sccache shared Rust crates between clones (422 hits, 1 miss) but recompiled 1,107 C and C++ files from bundled libraries. `SCCACHE_BASEDIRS_GIT_ROOT` did not change that, and the cause is unknown. In a clone at a path it had seen before, almost everything hit and the check took 85 to 88 s.
- A hit on an incremental crate does not bring its incremental data, so the first rebuild after an edit is slow.
- These runs predate the `build.rs` label fix. Without it, each snapshot hit recompiled workspace crates that had not changed. Bakery and a snapshot older than the checkout were not measured.

### Before

Measured on Bakery, 2026-12-22, before any of this was built.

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

## Options compared

| Option                                | Helps here                                                                                                                     | Limits and risks                                                                                                                                                                                                                           | Verdict                                                          |
| ------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------- |
| Fix the label                         | Every `check`, `build` and `test` in every checkout, on every host                                                             | Does not help the first build in a new checkout                                                                                                                                                                                            | **Done**                                                         |
| Pool target snapshots                 | First build in a new checkout: workspace libraries, test binaries, proc macros and links, for the selections the recipe covers | No help after an edit. Needs the [time rules](#file-times). Uses disk                                                                                                                                                                      | **Done**                                                         |
| sccache on local disk                 | Library crates with equal inputs, across paths with `SCCACHE_BASEDIRS`. Fills itself, needs no reseeding and is widely used    | Never caches binaries or test binaries. Incremental crates, which all our workspace crates are, and proc macros are opt-in. Recompiles bundled C code in each new path. Slow first rebuild after an edit. Adds a second store and a server | Reject for now. [Slower where it matters most](#against-sccache) |
| sccache shared by hosts               | M1 and M2 could share with each other, which snapshots cannot do                                                               | Same limits. Bakery's Linux output is useless to the Macs. Adds a network service and a wider trust boundary. Not measured                                                                                                                 | Reject for now                                                   |
| One `CARGO_TARGET_DIR` for all clones | Nothing safely                                                                                                                 | Clones produce the same unit hashes, so they overwrite each other, and Cargo can accept another clone's code as fresh. Cargo's build lock would also serialize the three permits                                                           | Reject. Wrong results                                            |
| Merge identical requests              | Same recipe, revision and environment                                                                                          | `share` already does this for overlapping runs. Agents mostly use `exec` on different edits, which cannot be merged                                                                                                                        | Keep as is                                                       |
| Cargo's own features                  | `checksum-freshness` would replace the time rules. `feature-unification` would cut variants                                    | Both are unstable, as are fine-grained locking and shared object storage. The installed stable 1.100.1 cannot use them                                                                                                                     | Recheck when stable                                              |

Sources: [Cargo build cache](https://doc.rust-lang.org/stable/cargo/reference/build-cache.html), [Cargo unstable features](https://doc.rust-lang.org/nightly/cargo/reference/unstable.html), [sccache and Rust](https://github.com/mozilla/sccache/blob/main/docs/Rust.md).

## Do not cache test results

Our Rust tests use real processes, ports, clocks, Git and jj, which no practical key covers. A cached pass would hide flaky and host-specific failures. `share` is the limit: it joins overlapping runs of one revision, and a later request runs again.
