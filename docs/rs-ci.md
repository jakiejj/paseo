# Continuous build and deploy of Paseo RS

Timers on M2 and bakery build the newest `fork/main` commit and deploy it with `paseo daemon upgrade`. The M1 also builds the RS iOS app and coordinates signing and installation. The upgrade mechanics (drain, handover, trial, anchor) are in [rs-deploy.md](rs-deploy.md); this page covers the loop around them.

## Hosts

| Host   | Builds                                                               | Deploys                                                              | State   |
| ------ | -------------------------------------------------------------------- | -------------------------------------------------------------------- | ------- |
| M2     | Mac daemon and Paseo RS.app (arm64, `PASEO_RS_CARGO_PROFILE=deploy`) | `daemon upgrade` with the bundle; the app is relaunched after a pass | enabled |
| bakery | Linux daemon and the web bundle                                      | `daemon upgrade` with the binary, web bundle swapped on a pass       | enabled |
| M1 Pro | Unsigned Paseo RS A and B iOS apps for each new `fork/main`          | Publishes both slots; asks M2 to install the inactive slot on iFirst | enabled |

The M2 and bakery run in parallel. Neither waits for the other's verdict.

The M1 Pro's daemon unit ships disabled (`scripts/ci/sh.paseo.rs.ci-m1.plist`). Its CI role also owns iOS distribution:

1. On a new `fork/main` revision, the M1 builds both unsigned variants with the pinned ET SDK. Slot A uses `sh.paseo.rs` / “Paseo RS A”; slot B uses `sh.paseo.rs.b` / “Paseo RS B”. Bakery keeps a separate archive and manifest with the revision, build number and checksum for each.
2. The M1 starts the M2 signer in a Paseo terminal on the M2 GUI session. The signer reads the known-good slot (initially A, the existing `sh.paseo.rs` app), signs the other slot, records its revision and build number, then installs it on iFirst only. The known-good app stays installed and untouched. SSH sessions cannot access the login keychain required by codesign.
3. The M2 selects a development profile for the target slot's bundle ID and iFirst's UDID. The currently installed profile UUID `56709a32-0a92-4020-802d-d9a7281bfeff` has the exact application identifier `82HNL64J77.sh.paseo.rs`; it does not cover slot B. Before the first B install, register `sh.paseo.rs.b` as an App ID and create/install a development profile for it that includes iFirst. The signer refuses an install when the matching profile is missing or expires within 48 hours.
4. The M1 daemon role still takes the M2's passed daemon bundle from bakery, checks its sha256 and `otool -L` (system libraries only), then runs `daemon upgrade`.

The iOS pipeline retries every timer tick. It reuses one checkout at `~/.paseo-rs/ci/ios-build`, keeping `node_modules` and skipping `npm ci` while the lockfile is unchanged. It rebuilds only when either bakery slot does not match the current `fork/main` revision. Once a slot has that revision and build number installed, later timer ticks skip it. The M2 never installs to another phone. Each app bundle ID has its own iOS data container, preferences and host list; the app has no shared App Group entitlement. A first install of slot B starts fresh and needs pairing. To set it up, open a host's **Pair devices** panel in the working slot, copy its pairing link, switch to the new slot, and use **Paste pairing link** from Welcome. The M1 never holds the signing identity or provisioning profiles. The About version label appends `(A)` or `(B)` after the build label.

Until the iFirst slot B profile is available, install the matching M2 signer first and use
`RS_CI_IOS_MODE=ifirst-a` when installing the M1 launchd job. Wait for any manual install to
finish before loading the job. This uses the existing timer and build counter, stages only
slot A, and sends the explicit `ifirst-a` command to the signer. The signer validates the exact
iFirst device, skips an already installed candidate, and refuses a build older than or equal to
a different recorded slot A build. This mode replaces slot A in place and leaves the known-good
selection alone. Omit the mode (or set it to `ab`) to return to the default A/B policy.

The M2 stores a `known-good` slot and one manifest plus signed `.app` per slot in `~/.ios-xfer/ab-slots/`. Each manifest records the slot, bundle ID, source revision, build number and signed app path. A new build installs into the other slot on iFirst only; the known-good app stays installed. Mark a slot known-good after you have checked it in the M2 GUI session:

```sh
paseo-rs-ios-sign-m2 status
paseo-rs-ios-sign-m2 mark-good B       # after confirming Paseo RS B works on iFirst
```

The next build then targets the slot opposite the recorded known-good one. Other phones are not in this flow; add them only when requested. Use `paseo-rs-ios-sign-m2 candidate <revision> --dry-run` to show the target slot without signing, changing slot state, or installing. Use `paseo-rs-ios-sign-m2 mark-good B --dry-run` to preview a known-good change. The M1 builder accepts `scripts/ci/rs-ios-m1.sh <repo> <state> <bakery> --dry-run` to preview the next two build numbers without reserving them, building or uploading.

## The loop

`scripts/rs-ci.sh <host> run` runs every five minutes (launchd `StartInterval` on the Macs, the `paseo-rs-ci.timer` user timer on bakery). Each run:

1. Takes a lock. A run that finds a build or trial still going exits.
2. Fetches `fork/main`. If it has not moved since the last run, it exits.
3. Builds only the newest commit. Commits that landed while a build was running are skipped; the next run picks up the newest.
4. On M1, after checking for a daemon bundle, the loop kickstarts the separate iOS LaunchAgent. That agent owns the build and M2 handoff, so it remains alive after the daemon loop exits. Launchd sends `SIGTERM` to background children when the daemon job exits, so the iOS build must run as its own job. Its five-minute interval retries builds, uploads, or installs that have not completed.
5. Deploys through the host's wrapper (`paseo-rs-deploy-mac` or `paseo-rs-deploy`), then waits for the verdict with `paseo daemon upgrades --wait`.
6. Records the verdict and sends one ntfy message per verdict.

The target's revision comes from jj (`main@fork`, nine characters). Every build runs with it in `PASEO_BUILD_REVISION`, and the stamp is that commit's committer time: `YYMMDDHHMM` in Pacific time (America/Los_Angeles, set explicitly because Bakery and the Macs run in different zones). The label people see is `<stamp>-<first 8 of revision>`, e.g. `2612140733-c8c76e54` for `c8c76e54f`, committed 2026-12-14 07:33 Pacific. The same commit gets the same label on every host and every rebuild. It shows in `paseo --version`, `host.info` and `daemon.status` (`version_label`), upgrade records (`to.label`), the desktop and web apps, and the iOS About screen as `<label> (A|B)`. `rust/crates/protocol/build.rs` and `scripts/build-revision.mjs` read the time from jj, then git, for the same revision the hash names (for a local build with changes, @'s committer time). An explicit `PASEO_BUILD_STAMP` wins; the Linux wrapper sets it because it also passes it to the web export. Builds without a revision (releases) show the plain version.

The label is for people. Verdicts, skip lists, `bundles/<revision>`, `pull-<revision>` and the iOS slot manifests stay keyed by the nine-character revision, and version comparisons use the plain package version. To split a label, take the first 10 characters as the stamp. A rebuild of the same commit has the same label, so it counts as the same build where builds are compared by label (the agent holder's build check in [rs-deploy.md](rs-deploy.md)).

The Linux web and Mac renderer caches must track the Rust adapter source separately from the app dependency builds. Metro bundles it directly, so an adapter update can leave every dependency build up to date while invalidating the export. Refresh the installed deploy wrappers when their cache inputs change. A reused web export keeps the label of the revision that produced it, so the web app's own label can name an older revision than the daemon it ships with.

Upstream iOS releases derive their build number from the package version and beta number, with a reserved stable value. The RS device CI uses a separate counter so multiple builds of the same app version are distinguishable on the phone. It reserves one number per slot build, starting above `19002999`. Keep `~/.paseo-rs/ci/ios-last-build-number` when migrating or cleaning the M1 CI state. If you lose it, restore the highest number previously reserved before resuming builds. Failed builds can leave gaps. `CFBundleShortVersionString` remains the app version, and the About label carries the revision and slot.

Rules:

- At most one deploy per host per 30 minutes. A newer commit that arrives inside the gap is built and deployed when the gap passes.
- A build failure marks the commit skipped on that host and keeps the current version. Building never waits for a deploy.
- On a home cut over to the agent session holder, the commit's `holder_upgrades_from_the_previous_build` test runs before the deploy, with the installed binary as the previous build, in CI's own clone and target (`RS_CI_TEST_DIR`, default `~/.paseo-rs/ci/holder-test`). A failure records `test-failed`, skips the commit and counts toward the pause, with the live daemon untouched. A commit that predates the test skips it.
- A failed trial marks the commit skipped on that host (the daemon also remembers it as `fail`, so `--force` is needed to retry). When the Mac daemon rejects a previously failed binary hash, the wrapper reports `SKIPPED` and CI stops retrying that commit. The prior failure is not counted again.
- A daemon that refuses to start the upgrade, such as with the canary on a holder home, is not a failure. The deploy wrapper prints `REFUSED <commit> <reason>` and exits 3, and CI records the verdict `refused`, alerts once per commit and tries the same commit again after the 30-minute gap. The commit is not skipped and the refusal does not count toward the pause.
- An inconclusive trial, where no canary provider could run a turn ([provider outages](rs-deploy.md#provider-outages)), is not a failure either. CI records the verdict `inconclusive`, alerts once per commit and tries the same commit again after the 30-minute gap. The commit is not skipped and the trial does not count toward the pause. The deploy wrapper's follower logs it as `inconclusive, not a build failure`.
- Three consecutive failures on one host pause its deploys (`~/.paseo-rs/ci/paused`) and send an alert. Builds continue. Clear the pause by deleting the file.
- The M2 signs iOS apps with identity `403AF9D5998C138C86448DB4F54F9E2029ED3D1C`. It selects a personal-team profile by team, slot bundle ID and iFirst's `ProvisionedDevices` entry; it refreshes a matching profile when fewer than 48 hours remain. The known profile `56709a32-0a92-4020-802d-d9a7281bfeff` covers A (`sh.paseo.rs`) only. Before the first B install, create and install a profile for `sh.paseo.rs.b` containing iFirst.
- Profile refresh uses `DEVELOPER_DIR=/Applications/Xcode-16.2.0.app`, which has the iOS platform needed by iFirst. Do not use Xcode 16.4 for profile refresh on this host. The signer does not build the real app for this: its packages need newer Swift tools than Xcode 16.2 has. It generates a one-file project with the slot's bundle ID in a temp dir, builds it for iFirst (or `generic/platform=iOS` when iFirst is unreachable), then deletes it. Automatic signing reuses any valid installed profile, so the signer first moves the bundle's profiles to `~/.ios-xfer/profile-backup/` and restores them if no later-expiring profile appears. `~/.ios-xfer/profile-renew.log` has one summary line per run (old and new UUID and expiry); raw xcodebuild output is in `profile-renew-xcodebuild.log`. Xcode 16.2 must be signed in to the team's Apple ID (Settings > Accounts). Personal-team profiles last 7 days, and installs alone may not come often enough, so the `sh.paseo.rs.ios-profile-m2` launch agent runs `renew-profile A` daily at 09:17 in the Aqua session and renews only when under 48 hours remain; each run logs `no renewal needed` or the renewal result. Run `paseo-rs-ios-sign-m2 renew-profile A [--force] [--dry-run]` to renew by hand.

## Concurrent builds (proposed)

Use one pool per host for deploys, holder checks, upstream sync and agent builds.
The existing per-host deploy lock still serializes publication and trials. A pool slot
is a private build directory, unrelated to the two iOS installation slots or a user's
[jj workspace](workspace-caches.md). Never borrow or clean an agent's checkout.

### Capacity and scheduling

Start with these limits. Count the existing dedicated build directories against them
as each host migrates. Create slots lazily and queue excess requests.

| Host   | Maximum build worktrees | Heavy phases at once | Preferred reuse                          |
| ------ | ----------------------: | -------------------: | ---------------------------------------- |
| Bakery |                       2 |                    1 | Linux deploy, then sync and verification |
| M2     |                       2 |                    1 | Mac deploy, then verification            |
| M1     |                       1 |                    1 | Both unsigned iOS variants in sequence   |

Keep the pool on one Btrfs volume on Bakery and one APFS volume per Mac, outside
watched projects. Give each slot a stable path so path-sensitive compilers stay warm.
When idle, a slot can serve any compatible job. Prefer the closest dependency and
target match. Run different hosts independently.

A host supervisor owns the queue, leases and resource budget. A job submits its
immutable source snapshot, build target, settings and requested checks. Include
unpublished jj changes in the snapshot. Pin the exact tree and commit metadata
before queueing. Never follow a moving bookmark during a build.

- Combine identical requests and return the result to every waiter. Cancel shared
  work only when the last waiter leaves. Replace obsolete queued deploys with the
  newest main revision. Keep explicitly requested revisions and merge checks.
- Schedule ready jobs by age, giving the next free slot to a waiting deploy after at
  most one intervening verification job. Prefer a short verification between deploys
  when main keeps moving. Never interrupt an active build to reclaim its slot.
- Charge npm installs, dependency builds, Rust compilation, typechecking, browser
  suites, Metro, packaging and Xcode to the same heavy-phase budget. Independent
  fetches and small tests may overlap. A parent reserves once and passes the budget
  to nested scripts, including Cargo and the provider gate. Bound their worker counts
  and serialize nested heavy steps. On Bakery start at two compiler workers and one
  browser worker.
- Before admission, reserve the phase's measured peak memory and expected disk growth
  plus headroom for the daemon and agents. Use conservative cold estimates until
  measurements exist. Hold new heavy work during sustained swap growth or OS memory
  pressure. Start with 4 GiB memory headroom on Bakery and 20 GiB free disk per host.
  If eviction cannot meet the disk floor, report the shortage and leave work queued.
  Raise concurrency only after representative overlapping builds fit.

For example, suppose a sync and two agent checks arrive on Bakery with the same
dependency key. The sync fills slot 1 and installs once. The checks wait for the
snapshot. Slot 2 can then clone the dependencies and run a small test while slot 1
compiles. The third job gets the first clean slot. If the two checks have identical
inputs and targets, both callers receive the same test result.

### What survives a build

| Data                          | Reuse boundary                                                                                                                                                                                                                   |
| ----------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Source objects and downloads  | Share a host-local object store and tool-managed npm, Cargo, browser and SDK download caches. Pin versions and respect each tool's locks.                                                                                        |
| Installed npm dependencies    | Publish a verified snapshot of root **and nested** `node_modules`. Give each slot a writable copy-on-write clone.                                                                                                                |
| Compiled dependencies         | Cache each package's outputs against its source, settings, toolchain and direct dependency keys. Include generated inputs. Keep the renderer's adapter input separate as described above.                                        |
| Rust and native intermediates | Keep Cargo targets and Xcode DerivedData private to a stable slot, partitioned by toolchain, target, SDK, flags and profile. Reuse only tool-validated intermediates. Seed new slots from a quiescent snapshot when relocatable. |
| Final artifacts and reports   | Publish by exact source, target, configuration and embedded version. Keep the manifest, checksums, logs and verdict outside the slot. Use the existing host handoff for compatible artifacts.                                    |
| Job state                     | Discard source edits, temporary homes, sockets, test databases, screenshots, local settings, build products and unpublished cache entries. Keep signing state, deployment history and iOS counters outside the pool.             |

For npm, hash the lockfile, all workspace manifests, effective install options,
platform, architecture, Node ABI, Node and npm versions, patches and install scripts
including their inputs. Recreate workspace links against the receiving checkout and
run checkout-specific setup there. Reject links back to another slot. Verify patched
packages, native modules and workspace resolution before reuse. A changed input or
unknown install side effect requires a clean install. Keep a cold `npm ci` verification
path for the [sync checks](upstream-sync.md#continuous-parity) and periodically compare
cold and warm outputs before allowing cache hits to replace that check.

Elect one producer per missing key **before** allocating worktrees to its waiters.
The producer uses a pool slot, builds privately, validates the result, then atomically
renames it into the cache on the same volume. Waiters hold neither a slot nor a build
permit. On failure discard the partial entry and elect one retry. Separate trusted
release inputs from experimental builds. Only verified trusted producers may populate
the release cache.

Keep a slot's source and dependency paths stable. Apply only the source delta between
snapshots. Avoid a recursive delete or copy across the checkout after every build.
On Btrfs, use a read-only subvolume snapshot and a writable child for a whole cache
when the layout permits it. Use the existing [workspace clone](workspace-caches.md)
for individual trees, including APFS clones on the Macs.
Reuse a dependency tree in place only if its contents and links still match the
published manifest. Otherwise restore from the snapshot using Btrfs reflinks or APFS
clones. Never hard-link mutable files between slots. Without clone support, reuse
verified local dependencies or install privately from the download cache.

### Release and recovery

1. Lease a slot exclusively with a host lock and a unique generation. Record the job,
   owner process identity, boot ID, process group and source revision. Give the job
   private output paths and temporary state.
2. After success, stage artifacts outside the slot and verify them before releasing
   the lease. Check that a deploy is still current before handing it off. Signing,
   uploading and waiting for a trial do not occupy a build slot.
3. On every exit, drain job-owned children, remove job state and restore the managed
   source tree to its clean baseline. Check tracked, untracked and ignored paths
   against an explicit cache allowlist. Return the slot only after validation.
4. After a crash, reconcile locks, generations and surviving children before reuse.
   A stale heartbeat alone cannot authorize cleanup. Quarantine ambiguous slots
   within the cap. Rebuild a damaged slot from verified snapshots once ownership
   is clear.
5. Evict least-recently-used, unleased cache generations under disk pressure.
   Measure reclaimed space on the volume because clones share blocks. Protect
   in-flight artifacts, rollback versions and known-good device builds.

### Rollout and acceptance

Start on Bakery with sync and agent builds. Route holder checks and deploys through
the same supervisor before enabling parallel admission. Replace the independent
Cargo build gate with inherited permits to avoid double acquisition. Migrate M2,
then M1 after measuring disk headroom. Keep the existing serial wrappers available
for rollback, with pooled admission paused and leases drained.

Record queue time, cache hit or miss reason, install count, peak memory, swap growth,
disk change, cleanup time and artifact identity. Test three simultaneous requests
against a two-slot pool, including two requests for the same cold install. Expect
one install, no third worktree and no concurrent heavy phases. Change a patch without
changing the lockfile and verify a miss. Kill a producer during publication, reboot
with a lease outstanding, and verify that the next job sees no partial cache or
previous job files. Compare clean and warm builds of the same revision, including
provider parity, version labels and normalized package contents.

## Daemon rollback

`paseo daemon upgrade --rollback` runs the build the last pass replaced (`<install>.previous`) through the same trial. `scripts/rs-ci.sh <host> rollback` does the same and reports to ntfy. A rollback is not a deploy of a new commit, so the commit it rolls off stays skipped.

## Status

`scripts/rs-ci.sh <host> status` prints the host's last commit and verdict and its three newest upgrade records. On bakery with `RS_CI_PEERS` set, it also reads each listed host's state over ssh. The state lives in `~/.paseo-rs/ci/last`, `verdict.<commit>` and `rs-ci.log`.

## Files

| File                                          | What                                                                                    |
| --------------------------------------------- | --------------------------------------------------------------------------------------- |
| `scripts/rs-ci.sh`                            | the loop, status and rollback (installed to `~/.local/bin/rs-ci.sh`)                    |
| `scripts/ci/rs-ios-m1.sh`                     | unsigned M1 app build, bakery upload and M2 handoff                                     |
| `scripts/ci/rs-ios-sign-m2.sh`                | select the slot opposite known-good, sign/install on iFirst, and record each slot build |
| `scripts/ci/sign-install.sh`                  | validate and re-sign one slot archive, then stage or install it on one iPhone           |
| `scripts/ci/find-ios-profile.py`              | select a profile by team, bundle ID and provisioned devices                             |
| `scripts/ci/sh.paseo.rs.ci-m2.plist`          | M2 timer (launchd `sh.paseo.rs.ci-m2`)                                                  |
| `scripts/ci/paseo-rs-ci.service` / `.timer`   | bakery timer (`paseo-rs-ci.timer`)                                                      |
| `scripts/ci/sh.paseo.rs.ci-m1.plist`          | M1 daemon CI timer, disabled by default                                                 |
| `scripts/ci/sh.paseo.rs.ios-profile-m2.plist` | M2 daily slot A profile renewal check                                                   |
| `scripts/ci/sh.paseo.rs.ci-m1-ios.plist`      | M1 iOS build/sign/install worker timer                                                  |
| `rust/scripts/paseo-rs-deploy-mac`            | M2 build and deploy wrapper                                                             |
| `rust/scripts/paseo-rs-deploy-linux`          | bakery build and deploy wrapper                                                         |

Run `scripts/ci/install.sh m2` on the M2 to install the signer and M2 timer. Run `scripts/ci/install.sh m1` on the M1 to install both agents and enable their timers; each plist records `RS_CI_REPO` for the checkout used by CI. Enable bakery's with `systemctl --user enable --now paseo-rs-ci.timer`.
