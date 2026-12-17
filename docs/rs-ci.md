# Continuous build and deploy of Paseo RS

Timers on the Macs and Bakery target the newest commit on the fork’s `main` branch and deploy it with `paseo daemon upgrade`. The M1 also builds the RS iOS app and coordinates signing and installation. The upgrade mechanics (drain, handover, trial, anchor) are in [rs-deploy.md](rs-deploy.md); this page covers the loop around them.

## Hosts

| Host   | Builds                                                               | Deploys                                                              | State   |
| ------ | -------------------------------------------------------------------- | -------------------------------------------------------------------- | ------- |
| M2     | Mac daemon and Paseo RS.app (arm64, `PASEO_RS_CARGO_PROFILE=deploy`) | `daemon upgrade` with the bundle; the app is relaunched after a pass | enabled |
| bakery | Linux daemon and the web bundle                                      | `daemon upgrade` with the binary, web bundle swapped on a pass       | enabled |
| M1 Pro | Unsigned Paseo RS A and B iOS apps                                   | Deploys the M2 desktop bundle and publishes both iOS slots           | enabled |

Before the holder test or app deployment on each host, CI asks the live daemon to update each enabled, installed provider CLI with a built-in updater (currently Claude and Codex). Check `rs-ci.log` for versions and failures. An unavailable daemon or updater leaves deployment running so you can ship fixes during an outage. A rollback rolls back Paseo only. Timer ticks with no deployment and iOS-only jobs leave providers alone.

M2 publishes its last two passed desktop builds in `~/.paseo-rs/ci/mac-bundles/<revision>`. M1 requests the exact nine-character revision from M2. It checks the archive checksum, arm64 support, linked libraries and daemon version before staging it. Each host runs its own upgrade trial.

Desktop transfers require direct SSH between `m1.local` and `m2.local` with existing host trust and noninteractive login. CI binds to the local address on a directly connected Ethernet or Wi-Fi interface. A gateway, tunnel, missing Bonjour record or unavailable peer means a cache miss. Desktop archives never travel through Bakery. The separate iOS pipeline still uses Bakery.

On a miss M2 builds immediately. M1 waits for a verified M2 bundle and retries on each timer tick, even if the revision stays the same. A missing or invalid archive leaves the installed app running. The iOS job runs independently.

The M1 Pro's daemon unit ships disabled (`scripts/ci/sh.paseo.rs.ci-m1.plist`). Its CI role also owns iOS distribution:

1. On a new `fork/main` revision, the M1 builds both unsigned variants with the pinned ET SDK. Slot A uses `sh.paseo.rs` / “Paseo RS A”; slot B uses `sh.paseo.rs.b` / “Paseo RS B”. Bakery keeps a separate archive and manifest with the revision, build number and checksum for each.
2. The M1 starts the M2 signer in a Paseo terminal on the M2 GUI session. The signer reads the known-good slot (initially A, the existing `sh.paseo.rs` app), signs the other slot, records its revision and build number, then installs it on iFirst only. The known-good app stays installed and untouched. SSH sessions cannot access the login keychain required by codesign.
3. The M2 selects a development profile for the target slot's bundle ID and iFirst's UDID. The currently installed profile UUID `56709a32-0a92-4020-802d-d9a7281bfeff` has the exact application identifier `82HNL64J77.sh.paseo.rs`; it does not cover slot B. Before the first B install, register `sh.paseo.rs.b` as an App ID and create/install a development profile for it that includes iFirst. The signer refuses an install when the matching profile is missing or expires within 48 hours.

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
2. Fetches `main` from `RS_CI_REMOTE`. The M2 uses `origin` in `~/github/paseo`. The M1 and Bakery default to `fork`. If it has not moved since the last run, it exits.
3. Builds only the newest commit. Commits that landed while a build was running are skipped; the next run picks up the newest.
4. On M1, before checking for a daemon bundle, the loop kickstarts the separate iOS LaunchAgent. That agent owns the build and M2 handoff, so it remains alive after the daemon loop exits. Launchd sends `SIGTERM` to background children when the daemon job exits, so the iOS build must run as its own job. Its five-minute interval retries builds, uploads, or installs that have not completed.
5. Deploys through the host's wrapper (`paseo-rs-deploy-mac` or `paseo-rs-deploy`), then waits for the verdict with `paseo daemon upgrades --wait`.
6. Records the verdict and sends one ntfy message per verdict.

The target's revision comes from jj (`main@fork`, nine characters). Every build runs with it in `PASEO_BUILD_REVISION`, and the stamp is that commit's committer time: `YYMMDDHHMM` in Pacific time (America/Los_Angeles, set explicitly because Bakery and the Macs run in different zones). The label people see is `<stamp>-<first 8 of revision>`, e.g. `2612140733-c8c76e54` for `c8c76e54f`, committed 2026-12-14 07:33 Pacific. The same commit gets the same label on every host and every rebuild. It shows in `paseo --version`, `host.info` and `daemon.status` (`version_label`), upgrade records (`to.label`), the desktop and web apps, and the iOS About screen as `<label> (A|B)`. `rust/crates/protocol/build.rs` and `scripts/build-revision.mjs` read the time from jj, then git, for the same revision the hash names (for a local build with changes, @'s committer time). An explicit `PASEO_BUILD_STAMP` wins; the Linux wrapper sets it because it also passes it to the web export. Builds without a revision (releases) show the plain version.

The label is for people. Verdicts, skip lists, `mac-bundles/<revision>`, `pull-<revision>` and the iOS slot manifests stay keyed by the nine-character revision, and version comparisons use the plain package version. To split a label, take the first 10 characters as the stamp. A rebuild of the same commit has the same label, so it counts as the same build where builds are compared by label (the agent holder's build check in [rs-deploy.md](rs-deploy.md)).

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

## Concurrent builds

Use `paseo-build` for local checks on Linux and macOS. The RS CLI exposes the
same commands under `paseo build`. Both use the same host pool across projects.
The scheduler runs in the calling processes so daemon upgrades leave leases intact.

### Working with several agents

Use the bundled [paseo-build skill](../rust/crates/skills/bundle/paseo-build/SKILL.md)
for implementation and verification. The daemon includes it when the skill
selection is `all`. For a custom selection, add `paseo-build`. Start a new
agent session to pick up the updated tools and skill catalog. You can ask for
parallel work in plain language.

On Linux and macOS the daemon prepends wrappers for installed tools to each
new agent provider's PATH. Common Cargo, npm, Bun, pnpm, Yarn, Turbo, TypeScript,
Vitest and Xcode build commands take a heavy permit in their current directory.
The wrappers keep the ordinary working directory and exit status. They do not
infer a recipe, copy the checkout or combine runs. Use an explicit recipe for
those benefits. A provider that resets PATH, a command with an absolute path,
or a custom script the wrappers don't recognize can bypass admission. Use
`exec` for those jobs. Keep interactive commands and long-running services
outside the gate.

For branches that predate the pool, run
`paseo-build register --from /trusted/main/paseo.json` in each project on the
host. Use a trusted file because recipes execute commands. Workspaces sharing
the same remote URL inherit those recipes when their own `buildPool` section
is absent. To replace one known outdated section as well, pass
`--supersede /path/to/old/paseo.json`. Other branch recipes keep precedence.
Registration saves a copy, so repeat it when the defaults change. Check
`paseo-build list` from the older branch before running a recipe.

A host can prepend a private toolchain to recipe and in-place build commands by
placing the executables in `toolchains/<project-key>/bin` under the pool root.
The key is the same directory name used under a slot's `targets`. Checkouts
with different remote URL spellings have separate toolchains. The pool never
changes the login shell's Node or package manager.

```bash
paseo-build list
paseo-build run rust-check
paseo-build run lint --revision <commit>
paseo-build exec -- npm run typecheck --workspace=@getpaseo/app
paseo-build status
```

- Use `run` in a trusted checkout with a `paseo.json` recipe. It snapshots jj
  changes before queueing. A Git-only checkout needs a clean tree or an explicit
  commit. The job receives tracked files from Git archive, so ignored files,
  repository metadata and local services are unavailable. Keep any steps that
  need each other's outputs together.
- Use `exec --` for non-interactive builds that must write to an existing checkout.
  It reserves heavy capacity and leaves that directory alone afterward. Avoid
  overlapping writes in the same checkout. Deploys, holder tests, upstream sync,
  and setup scripts use this mode when the standalone binary is installed.
  Their dedicated directories and publication locks stay separate.
- Run inexpensive reads and small independent tests directly. For a lightweight
  snapshot check set `light: true` and omit installs. Each light job takes one
  slot. A regular recipe takes one slot and one heavy permit. Nested `exec`
  calls inherit the heavy permit. Keep daemons, services, signing sessions and
  detached work outside the pool. Children share a process group that is stopped
  when the build ends.

### Capacity and installation

Build with `cd rust && cargo build --release -p paseo-build`. Install the executable
from the Cargo target directory at `~/.local/bin/paseo-build` on each host.
Without it, installed scripts use their original serial commands. Put
`~/.paseo-rs/build-pool` on Btrfs or APFS outside any watched project. You can
override the root with an absolute `PASEO_BUILD_HOME`. Set `limits.json` there
when the pool is idle. Defaults are

```json
{ "slots": 2, "heavy": 1, "freeDiskGib": 20, "freeMemoryMib": 4096, "generations": 2 }
```

Use one slot on M1. Each host schedules independently. The slot limit covers
temporary build trees. It leaves agent editing workspaces and iOS installation
slots alone. Jobs wait in arrival order within each class. Low disk space pauses
admission and low available memory holds heavy work. Check `status` for capacity
and the waiting count before raising concurrency. Commands outside the pool can
still consume resources.

### Reuse and cleanup

Define recipes in `buildPool.recipes` in the project's `paseo.json`. Each step
has a relative `dir` and a `cmd` argument array. Enable `share` only for repeatable
checks without published files. Overlapping requests for the same project,
revision, recipe and environment can share a success. If the first run fails or
is cancelled, another waiter runs its own check. A later independent request
always runs again.

- `installs` names each package root and manager (npm, Bun or pnpm). Include
  extra files that affect installation in `inputs` relative to the project root.
  Use `private: true` if install scripts write required files outside
  `node_modules` or depend on machine state the cache cannot identify.
  A writer publishes a completed install atomically. Other jobs receive private
  copy-on-write clones. If cloning fails, the job installs privately.
  See [workspace caches](workspace-caches.md) for interactive checkouts.
- Keep Cargo targets private to the slot and project. Turbo uses its own cache
  keys within a project and step directory. Tests that must run every time
  should bypass Turbo's result cache.
- Declare individual files in `outputs` to publish a result directory on success.
  The caller owns published results. Source and scratch files disappear on exit.
  A killed supervisor leaves the slot unavailable while its process group is
  alive. The next lease clears leftover job files before unpacking a new tree.
  Only dependency snapshots rotate automatically. Reclaim old results and
  compiler caches while idle if the disk floor blocks new jobs.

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
| `rust/scripts/paseo-rs-deploy-mac`            | Mac build and deploy wrapper                                                            |
| `rust/scripts/paseo-rs-deploy-linux`          | bakery build and deploy wrapper                                                         |

Run `scripts/ci/install.sh m2` on the M2 to install the signer and M2 timer. Run `scripts/ci/install.sh m1` on the M1 to install both agents and enable their timers; each plist records `RS_CI_REPO` for the checkout used by CI. Enable bakery's with `systemctl --user enable --now paseo-rs-ci.timer`.
